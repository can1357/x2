//! Suspendable execution contexts (ADR 0179): the VM side of greenlet's switching.
//!
//! An [`ExecContext`] is one Python execution that can be suspended on a thread block and
//! resumed later on the same block, while other executions run there. All executions of a
//! block share the OS thread, its native stack, its runtime and every per-thread field
//! except the *swap set*, which [`switch`] exchanges:
//!
//! - the ABI thread's `pc`, `base`, `depth`, value-stack bounds and mark, and both root lists
//!   ([`Thread::exchange_execution`]);
//! - `VmLocal`'s handled-exception top, driver floor, recording-suspension count and JIT
//!   stepping flag;
//! - the block's [`CURRENT_CONTEXT`] (the `contextvars` context).
//!
//! The pending exception (and the unwinder's `last_annotated` mark for it) stays with the
//! thread, as CPython's stays in the shared `PyThreadState`: an exception pending at a switch
//! propagates in the execution resumed (greenlet's `throw()` and the death of a greenlet
//! that raised).
//!
//! The thread's own execution, on the block's value stack, is not a context: it runs until
//! a context takes it over as the *save* side of a switch, and resumes when that context is
//! restored. Every other execution runs on its context's own value stack (reserved when the
//! context first starts, [`EXEC_STACK_BYTES`]) above its own bottom handled-exception entry.
//! A freed context's value stack goes back to the process's pool of free stacks
//! ([`EXEC_STACK_POOL_REGIONS`]), which the next starting context takes it from.
//!
//! A switch does not touch the native stack: the caller (greenlet's `slp_switch`) moves it.
//! While suspended, a context lists itself on its block, so every collection reports its value
//! stack (precisely, through [`frame::report_stack`]), its saved values and the heap copy of
//! its native-stack slice that the caller spilled ([`ExecContext::set_stack_copy`],
//! conservatively). The saved root lists are not walked: their nodes live in native frames
//! that are either still in place above the running execution's stack pointer (the running
//! thread's own scan covers them) or inside a registered copy.
//!
//! Of the copy, only the words at or above the innermost driver floor the execution had when
//! it was suspended are scanned, as an explicit `gc.collect()` scans the running stack
//! (vm.md §13: the frames below a driver's floor — the call into the switching C code and that
//! code — hold no `Value` that is not also in the value stack, a constant, a registered root
//! or a counted C reference). Their stale words would otherwise keep the suspended greenlet
//! itself, and all it reaches, alive for as long as it stays suspended. A context suspended
//! while a JIT trace ran, or outside any driver, has its whole copy scanned.

use core::mem::replace;
use core::ops::Range;
use core::ptr::{NonNull, null, null_mut};

use abi::{FRAME_HEADER_SLOTS, FUNC_SLOT, Thread, Value};
use gc::Roots;
use objects::{Exc, Gc, PyResult};

use crate::frame;
use crate::function::Function;
use crate::registry::StateKey;
use crate::stack::{StackPool, StackRegion};
use crate::state::{ExcEntry, VmThread};
use crate::threads::{ThreadState, fresh_thread};
use crate::trace::{self, ExecTrace};
use crate::traceback;

/// The running execution's `contextvars` context, `UNBOUND` until it is first needed: a
/// per-thread key whose value [`switch`] exchanges with each execution.
pub static CURRENT_CONTEXT: StateKey = StateKey::new("contextvars.context");

/// Usable bytes of an execution context's value stack. Only pages its frames reach become
/// resident on native hosts; browser linear memory is allocated eagerly.
pub const EXEC_STACK_BYTES: usize = 8 << 20;

/// The most free execution-context value stacks the process keeps for reuse.
///
/// Native hosts keep up to 8 GiB of address space, each region keeping at most
/// `stack::POOL_RESIDENT_BYTES` resident.
#[cfg(not(target_os = "emscripten"))]
pub const EXEC_STACK_POOL_REGIONS: usize = 1024;

/// Browser linear memory cannot decommit unused pages, so retain only one free stack.
#[cfg(target_os = "emscripten")]
pub const EXEC_STACK_POOL_REGIONS: usize = 1;

/// The free execution-context value stacks of the process (ADR 0179 "Stack regions").
static EXEC_STACKS: StackPool = StackPool::new(EXEC_STACK_BYTES, EXEC_STACK_POOL_REGIONS);

/// A reference a native call in progress holds, and the function releasing it
/// ([`VmThread::hold_while_running`]).
type Held = (*mut (), unsafe fn(*mut ()));

/// What a context holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// No execution: restoring the context starts a new one on its own value stack.
    Idle,
    /// A suspended execution: the thread's own (`thread_own`), or one on the context's value
    /// stack.
    Suspended { thread_own: bool },
    /// Its execution, on its own value stack, runs on its block.
    Running,
}

/// A suspendable execution (module docs). Boxed: its address is the C API handle, and its
/// bottom handled-exception entry is linked by address while its execution runs.
#[derive(Debug)]
pub struct ExecContext {
    /// What the context holds.
    phase: Phase,
    /// The block it is suspended or running on; null while idle, and once that block's
    /// thread ended (the context is orphaned and can never run again).
    owner: *mut ThreadState,
    /// While suspended: the ABI fields of the swap set. Its links stay null.
    th: Thread,
    /// While suspended: the top of the handled-exception stack.
    exc_top: *const ExcEntry,
    /// While suspended: the innermost driver's native-stack floor.
    driver_native_sp: *const u8,
    /// While suspended: nested activations running with the recording suspended.
    recording_suspended: u32,
    /// While suspended: whether the `match` driver was stepping for a JIT trace.
    jit_stepping: bool,
    /// While suspended: the [`CURRENT_CONTEXT`] value.
    context: Value,
    /// The bottom handled-exception entry of an execution on this context's value stack.
    exc_bottom: ExcEntry,
    /// The context's value stack, reserved when it first starts an execution.
    stack: Option<StackRegion>,
    /// The heap copy of the native-stack slice spilled while suspended; empty when none.
    copy: Range<usize>,
    /// The native-stack address the first byte of `copy` was spilled from.
    copy_origin: usize,
    /// While suspended: the driver floor below which its native frames hold no sole
    /// reference ([`VmThread::untraced_driver_native_sp`]); 0 when there is none.
    native_floor: usize,
    /// While suspended: the execution's trace shadow stack.
    trace: ExecTrace,
    /// Whether the context is on the interpreter's orphan list: it held a suspended execution
    /// on its own value stack when its thread ended.
    orphaned: bool,
    /// References the native calls in progress in its execution hold, innermost last, each
    /// with the function releasing it ([`VmThread::hold_while_running`]). A call releases its
    /// own when it returns; [`free`] releases those of an execution it drops, whose calls never
    /// return.
    held: Vec<Held>,
    /// The previous context on the same list (`owner`'s suspended list or the orphan list),
    /// null at the head.
    prev: *mut Self,
    /// The next context on the same list, null at the end.
    next: *mut Self,
}

impl ExecContext {
    /// An idle context: it holds no execution and reserves no value stack yet.
    pub fn new() -> Box<Self> {
        Box::new(Self {
            phase: Phase::Idle,
            owner: null_mut(),
            th: Thread::new(null_mut(), null_mut()),
            exc_top: null(),
            driver_native_sp: null(),
            recording_suspended: 0,
            jit_stepping: false,
            context: Value::UNBOUND,
            exc_bottom: ExcEntry::unlinked(),
            stack: None,
            copy: 0..0,
            copy_origin: 0,
            native_floor: 0,
            trace: ExecTrace::default(),
            orphaned: false,
            held: Vec::new(),
            prev: null_mut(),
            next: null_mut(),
        })
    }

    /// Whether the context holds a suspended execution that can still be resumed (its thread
    /// has not ended).
    pub const fn is_suspended(&self) -> bool {
        matches!(self.phase, Phase::Suspended { .. }) && !self.owner.is_null()
    }

    /// Registers `copy` (empty: none) as the heap copy of the native-stack slice the caller
    /// spilled from `origin` upward for this context's execution.
    ///
    /// A collection scans it conservatively while the context is suspended (module docs).
    /// Replaces the previous copy, which the caller moved or freed.
    ///
    /// # Safety
    /// `copy` is readable memory that stays allocated until replaced here or the context is
    /// freed, and nothing writes it during a collection.
    pub const unsafe fn set_stack_copy(&mut self, origin: usize, copy: Range<usize>) {
        self.copy_origin = origin;
        self.copy = copy;
    }

    /// The part of the registered copy a collection scans: what was spilled from at or above
    /// the saved driver floor.
    fn scanned_copy(&self) -> Range<usize> {
        let len = self.copy.end - self.copy.start;
        let skip = if self.native_floor == 0 {
            0
        } else {
            self.native_floor.saturating_sub(self.copy_origin).min(len)
        };
        self.copy.start + skip..self.copy.end
    }

    /// The next context suspended on the same block, null at the end.
    pub(crate) const fn next_suspended(&self) -> *mut Self {
        self.next
    }

    /// The handled exception of the bottom entry of an execution on this context's stack.
    pub(crate) const fn bottom_handled(&self) -> Value {
        self.exc_bottom.value()
    }

    /// The addresses of the context's own value stack, once reserved.
    pub(crate) fn own_stack(&self) -> Option<Range<usize>> {
        self.stack
            .as_ref()
            .map(|stack| stack.start().addr()..stack.end().addr())
    }

    /// Forgets the context's block, whose thread ended: the context can never run again.
    ///
    /// A suspended execution on its own value stack joins `orphans` (the interpreter's list,
    /// `None` at the interpreter's end): its frames stay readable and reported until the owner
    /// frees the context (`gr_frame` of a greenlet whose thread ended). Anything else drops
    /// its saved values, which point into the ended block or are no longer reported.
    pub(crate) fn orphan(&mut self, orphans: Option<&mut *mut Self>) {
        self.owner = null_mut();
        self.prev = null_mut();
        self.next = null_mut();
        if let Some(head) = orphans
            && self.phase == (Phase::Suspended { thread_own: false })
        {
            self.orphaned = true;
            // SAFETY: the list's contexts are live; the old head, if any, is linked.
            unsafe { link_at(head, &raw mut *self) };
            return;
        }
        self.context = Value::UNBOUND;
        self.exc_bottom.clear();
        self.copy = 0..0;
        self.trace = ExecTrace::default();
    }

    /// Reports what a suspended context holds (module docs).
    ///
    /// # Safety
    /// The context is suspended on a registered block and a collection is reporting roots;
    /// its saved frames are linked through complete headers and its copy is readable.
    pub(crate) unsafe fn report(
        &mut self,
        roots: &mut Roots<'_>,
        margin: usize,
        js_liveness: bool,
    ) {
        // SAFETY: caller contract: the saved fields describe a frozen value stack.
        unsafe { frame::report_stack(&raw mut self.th, roots, margin, js_liveness) };
        roots.values(&[self.exc_bottom.value(), self.context]);
        self.trace.report(roots);
        let copy = self.scanned_copy();
        if !copy.is_empty() {
            // SAFETY: caller contract: the registered copy stays readable and unchanged.
            unsafe { roots.conservative(copy) };
        }
        let this = &raw const *self;
        roots.label(|_| format!("suspended execution context {this:p}"));
    }

    /// Prepares an idle context to start a new execution on its own value stack, `depth`
    /// frames deep (the starting execution's depth, as greenlet's new greenlets inherit their
    /// creator's recursion depth). Touches nothing the running execution uses.
    fn prepare_start(&mut self, vm: &mut VmThread) -> PyResult<()> {
        let stack = match self.stack.take() {
            Some(stack) => stack,
            None => EXEC_STACKS
                .take()
                .map_err(|_| vm.rt.raise(Exc::MemoryError, NO_STACK))?,
        };
        self.th = fresh_thread(&stack);
        self.th.depth = vm.rt.th.depth;
        self.stack = Some(stack);
        self.exc_bottom = ExcEntry::unlinked();
        self.exc_top = &raw const self.exc_bottom;
        self.driver_native_sp = null();
        self.recording_suspended = 0;
        self.jit_stepping = false;
        self.context = Value::UNBOUND;
        self.trace = ExecTrace::fresh();
        Ok(())
    }

    /// Gives the context's value stack, if it has one, back to the pool: the context is about
    /// to be freed and nothing refers to the stack any more (its frames returned, or their
    /// frame objects were detached).
    ///
    /// `saved`: its saved ABI fields are its stack's (a suspended execution on it, or the
    /// execution that just ended there). The slots its executions may have written then lie
    /// below its high-water mark plus the JIT's margin (`frame::report_stack`); otherwise (a
    /// context freed while running, its block's thread having ended) the whole stack counts
    /// as written.
    fn release_stack(&mut self, vm: &VmThread, saved: bool) {
        let Some(stack) = self.stack.take() else {
            return;
        };
        let dirty_end = if saved && self.th.stack_start == stack.start() {
            let margin = vm.jit_engine_ptr().map_or(0, |engine| {
                // SAFETY: a registered engine lives as long as this interpreter.
                unsafe { engine.as_ref() }.stack_margin()
            });
            self.th.high_water.wrapping_add(margin).min(stack.end())
        } else {
            stack.end()
        };
        // SAFETY: the stack came from `EXEC_STACKS`, nothing refers to it (above), and the
        // slots at or above `dirty_end` hold zero bits or `None` (rule F1).
        unsafe { EXEC_STACKS.give_back(stack, dirty_end) };
    }

    /// Whether a suspended execution on the context's own value stack still has Python
    /// frames (above the sentinel the stack starts with).
    fn holds_frames(&self) -> bool {
        self.phase == (Phase::Suspended { thread_own: false })
            && self.th.base > self.th.stack_start.wrapping_add(FRAME_HEADER_SLOTS)
    }
}

/// `MemoryError` message: a new execution's value stack could not be mapped.
const NO_STACK: &str = "cannot reserve the value stack of an execution context";
/// `SystemError` message: the context to resume is running.
const RUNNING: &str = "cannot switch to a running execution context";
/// `SystemError` message: the context to resume is suspended on another (or an ended) thread.
const OTHER_THREAD: &str = "cannot switch to an execution context of another thread";
/// `SystemError` message: the same context on both sides of a switch.
const SAME: &str = "an execution context cannot be switched into itself";
/// `SystemError` message: no context to end while the thread's own execution runs.
const NO_END: &str = "only the execution of a context can end at a switch";
/// `SystemError` message: the save side is neither the running context nor an idle one
/// taking over the thread's own execution.
const SAVE: &str =
    "an execution context saves only the running execution, or the thread's own one when idle";
/// `SystemError` message: ending an execution that still has Python frames.
const STILL_RUNNING: &str = "an execution context cannot end while it runs Python frames";
/// `SystemError` message: freeing the running context.
const FREE_RUNNING: &str = "cannot free the running execution context";
/// `SystemError` message: reading or setting the `contextvars` context of a context that
/// holds no suspended execution.
const NOT_SUSPENDED: &str = "the execution context holds no suspended execution";

/// Links `context` at the head of the list `head` starts.
///
/// # Safety
/// The list's contexts and `context` are live; `context` is unlinked.
unsafe fn link_at(head: &mut *mut ExecContext, context: *mut ExecContext) {
    // SAFETY: caller contract; the old head, if any, is a linked context.
    unsafe {
        (*context).prev = null_mut();
        (*context).next = *head;
        if !head.is_null() {
            (**head).prev = context;
        }
        *head = context;
    }
}

/// Links `context` at the head of `state`'s suspended list.
///
/// # Safety
/// Both are live; `context` is unlinked.
unsafe fn link(state: *mut ThreadState, context: *mut ExecContext) {
    // SAFETY: caller contract.
    unsafe { link_at(&mut (*state).exec_suspended, context) };
}

/// Unlinks `context` from its owner's suspended list.
///
/// # Safety
/// `context` is suspended on the live block `(*context).owner`.
unsafe fn unlink(context: *mut ExecContext) {
    // SAFETY: caller contract.
    unsafe { unlink_at(&mut (*(*context).owner).exec_suspended, context) };
}

/// Unlinks `context` from the list `head` starts.
///
/// # Safety
/// `context` is linked in that list.
unsafe fn unlink_at(head: &mut *mut ExecContext, context: *mut ExecContext) {
    // SAFETY: caller contract; the neighbours are linked contexts of the same list.
    unsafe {
        let (prev, next) = ((*context).prev, (*context).next);
        if prev.is_null() {
            *head = next;
        } else {
            (*prev).next = next;
        }
        if !next.is_null() {
            (*next).prev = prev;
        }
        (*context).prev = null_mut();
        (*context).next = null_mut();
    }
}

/// Moves the running execution's swap set into `context`, and the block's into the context's
/// old saved fields (which the caller overwrites next).
///
/// # Safety
/// `context` is live and not the running context's saved state being read elsewhere.
unsafe fn save(vm: &mut VmThread, context: *mut ExecContext) {
    // SAFETY: caller contract; the context is a separate allocation from the block.
    let context = unsafe { &mut *context };
    vm.rt.th.exchange_execution(&mut context.th);
    context.exc_top = vm.local.exc_top.get();
    context.native_floor = vm.untraced_driver_native_sp().addr();
    context.driver_native_sp = replace(&mut vm.local.driver_native_sp, null());
    context.recording_suspended = replace(&mut vm.local.recording_suspended, 0);
    context.jit_stepping = replace(&mut vm.local.jit_stepping, false);
    context.context = vm.state(&CURRENT_CONTEXT);
    context.trace = trace::take_exec_trace(vm);
}

/// Makes `context`'s saved swap set the running execution's.
///
/// # Safety
/// `context` is live and holds an execution prepared or suspended for this block.
unsafe fn restore(vm: &mut VmThread, context: *mut ExecContext) {
    // SAFETY: caller contract.
    let context = unsafe { &mut *context };
    vm.rt.th.exchange_execution(&mut context.th);
    vm.local.exc_top.set(context.exc_top);
    vm.local.driver_native_sp = context.driver_native_sp;
    vm.local.recording_suspended = context.recording_suspended;
    vm.local.jit_stepping = context.jit_stepping;
    let value = replace(&mut context.context, Value::UNBOUND);
    vm.set_state(&CURRENT_CONTEXT, value);
    trace::restore_exec_trace(vm, core::mem::take(&mut context.trace));
}

/// Suspends the running execution into `save_into` and resumes `restore_from`'s.
///
/// Both run on the calling thread's block (module docs). `restore_from` either holds an execution suspended
/// on this block or is idle, which starts a new execution on its own value stack (the
/// caller then runs it, typically by calling into Python). `save_into` is the running
/// context, or an idle one while the thread's own execution runs; `None` ends the running
/// context's execution, whose frames must all have returned, and frees that context.
///
/// An active JIT recording is aborted, as at a GIL release. Raises `SystemError` for
/// arguments outside these rules and `MemoryError` when a new value stack cannot be
/// reserved; nothing changes then.
///
/// # Safety
/// Both contexts are live (from [`ExecContext::new`], not freed). The caller moves the native
/// stack to match before running anything that reads the native stack of the restored
/// execution, and runs no Python and makes no allocation in between.
pub unsafe fn switch(
    vm: &mut VmThread,
    save_into: Option<NonNull<ExecContext>>,
    restore_from: NonNull<ExecContext>,
) -> PyResult<()> {
    let state = vm.thread_state();
    let target = restore_from.as_ptr();
    // SAFETY: the running block is registered while it runs Python.
    let running = unsafe { (*state).exec_running };
    // SAFETY: caller contract: both contexts are live.
    unsafe {
        match (*target).phase {
            Phase::Running => return Err(vm.rt.raise(Exc::SystemError, RUNNING)),
            Phase::Suspended { .. } if (*target).owner != state => {
                return Err(vm.rt.raise(Exc::SystemError, OTHER_THREAD));
            }
            _ => {}
        }
        match save_into {
            Some(save) if save == restore_from => {
                return Err(vm.rt.raise(Exc::SystemError, SAME));
            }
            None if running.is_null() => {
                return Err(vm.rt.raise(Exc::SystemError, NO_END));
            }
            None if vm.rt.th.base > vm.rt.th.stack_start.wrapping_add(FRAME_HEADER_SLOTS) => {
                return Err(vm.rt.raise(Exc::SystemError, STILL_RUNNING));
            }
            Some(save)
                if save.as_ptr() != running
                    && !(running.is_null() && (*save.as_ptr()).phase == Phase::Idle) =>
            {
                return Err(vm.rt.raise(Exc::SystemError, SAVE));
            }
            _ => {}
        }
        if (*target).phase == Phase::Idle {
            (*target).prepare_start(vm)?;
        }
    }
    vm.abort_recording("execution context switch");
    let leaving = save_into.map_or(running, NonNull::as_ptr);
    // SAFETY: `leaving` is the running context or the idle one taking the thread's own
    // execution, `target` holds a prepared or suspended execution of this block; all three are
    // live and distinct allocations.
    unsafe {
        save(vm, leaving);
        restore(vm, target);
        if let Some(save) = save_into {
            let save = save.as_ptr();
            (*save).phase = Phase::Suspended {
                thread_own: running.is_null(),
            };
            (*save).owner = state;
            link(state, save);
        }
        match (*target).phase {
            Phase::Suspended { thread_own: true } => {
                unlink(target);
                (*target).phase = Phase::Idle;
                (*target).owner = null_mut();
                (*state).exec_running = null_mut();
            }
            Phase::Suspended { thread_own: false } => {
                unlink(target);
                (*target).phase = Phase::Running;
                (*state).exec_running = target;
            }
            Phase::Idle => {
                (*target).phase = Phase::Running;
                (*target).owner = state;
                (*state).exec_running = target;
            }
            Phase::Running => unreachable!("checked above"),
        }
        if save_into.is_none() {
            // The ended execution's frames have all returned: nothing refers to its value
            // stack any more.
            (*running).release_stack(vm, true);
            drop(Box::from_raw(running));
        }
    }
    vm.threads_mut().advance_epoch();
    Ok(())
}

/// Frees `context`, which must not be the running one.
///
/// A suspended execution it holds is dropped without unwinding (its thread ended, or its owner gave it up): the frame objects
/// of its frames stop reading its value stack, which is unmapped.
///
/// # Safety
/// `context` came from [`ExecContext::new`] (boxed) and is not used again; the calling thread
/// holds the GIL.
pub unsafe fn free(vm: &mut VmThread, context: NonNull<ExecContext>) -> PyResult<()> {
    let context = context.as_ptr();
    // SAFETY: caller contract.
    unsafe {
        let owner = (*context).owner;
        if (*context).phase == Phase::Running && !owner.is_null() {
            return Err(vm.rt.raise(Exc::SystemError, FREE_RUNNING));
        }
        if !owner.is_null() {
            if (*context).holds_frames()
                && let Some(range) = (*context).own_stack()
            {
                traceback::detach_frame_objects(&mut vm.rt, &mut (*owner).states, range);
            }
            unlink(context);
        } else if (*context).orphaned {
            // `frame` registered its frames' objects with the calling threads' registries.
            if (*context).holds_frames()
                && let Some(range) = (*context).own_stack()
            {
                let mut block = vm.threads().head();
                while !block.is_null() {
                    traceback::detach_frame_objects(
                        &mut vm.rt,
                        &mut (*block).states,
                        range.clone(),
                    );
                    block = (*block).next();
                }
            }
            unlink_at(vm.threads_mut().orphans_mut(), context);
        }
        let held = core::mem::take(&mut (*context).held);
        let saved = (*context).phase == (Phase::Suspended { thread_own: false });
        (*context).release_stack(vm, saved);
        drop(Box::from_raw(context));
        // The dropped execution's native calls never return: release what they hold, last
        // (a release may run deallocators that free other contexts).
        for &(object, release) in held.iter().rev() {
            release(object);
        }
    }
    Ok(())
}

/// The frame object of the innermost Python frame of the suspended execution `context` holds.
///
/// It is greenlet's `gr_frame`: `None` when the context holds none or has no frame. On the
/// calling thread's block, or for an orphaned context (its thread ended), it is a live frame
/// object; on another thread's block, a detached copy (as `sys._current_frames()` makes for a
/// parked thread).
///
/// # Safety
/// `context` is live; the calling thread holds the GIL.
pub unsafe fn frame(vm: &mut VmThread, context: NonNull<ExecContext>) -> PyResult<Value> {
    let context = context.as_ptr();
    // SAFETY: caller contract; a suspended context's saved frames stay in place.
    unsafe {
        let readable = (*context).is_suspended() || (*context).orphaned;
        if !readable || (*context).th.pc.is_null() {
            return Ok(Value::NONE);
        }
        let (base, pc) = ((*context).th.base, (*context).th.pc);
        if Gc::<Function>::exact(frame::header(base, FUNC_SLOT)).is_none() {
            // Only the sentinel is left: every frame returned.
            return Ok(Value::NONE);
        }
        if (*context).owner == vm.thread_state() || (*context).orphaned {
            traceback::live_frame(vm, base, pc)
        } else {
            traceback::parked_frame(vm, base, pc)
        }
    }
}

/// The `contextvars` context of the execution `context` holds suspended, or of the running
/// execution for `None`; `UNBOUND` when it has none yet.
///
/// # Safety
/// `context` is live; the calling thread holds the GIL.
pub unsafe fn context(vm: &mut VmThread, context: Option<NonNull<ExecContext>>) -> PyResult<Value> {
    let Some(context) = context else {
        return Ok(vm.state(&CURRENT_CONTEXT));
    };
    // SAFETY: caller contract.
    unsafe {
        // An orphaned context of a thread-own execution dropped its values.
        if !matches!((*context.as_ptr()).phase, Phase::Suspended { .. }) {
            return Err(vm.rt.raise(Exc::SystemError, NOT_SUSPENDED));
        }
        Ok((*context.as_ptr()).context)
    }
}

/// Makes `value` (a `contextvars.Context`, or `UNBOUND` for none) the context of the
/// execution `context` holds suspended, or of the running execution for `None`.
///
/// # Safety
/// `context` is live; the calling thread holds the GIL.
pub unsafe fn set_context(
    vm: &mut VmThread,
    context: Option<NonNull<ExecContext>>,
    value: Value,
) -> PyResult<()> {
    let Some(context) = context else {
        vm.set_state(&CURRENT_CONTEXT, value);
        return Ok(());
    };
    // SAFETY: caller contract; a suspended or orphaned context's saved values are roots of
    // every collection, so the store needs no barrier.
    unsafe {
        if !(*context.as_ptr()).is_suspended() && !(*context.as_ptr()).orphaned {
            return Err(vm.rt.raise(Exc::SystemError, NOT_SUSPENDED));
        }
        (*context.as_ptr()).context = value;
    }
    Ok(())
}

impl VmThread {
    /// Records that a native call starting now holds `object` until it returns, when the
    /// running execution is a context's (ADR 0179); `release` frees it if the context is freed
    /// with the call still in progress (a greenlet dropped while suspended in it). Returns
    /// whether it was recorded: then [`Self::unhold`] must follow when the call returns. One
    /// load and nothing else while the thread's own execution runs.
    ///
    /// # Safety
    /// `release(object)` is sound to call once, from any thread holding the GIL, instead of the
    /// caller's own release.
    #[inline]
    pub unsafe fn hold_while_running(
        &mut self,
        object: *mut (),
        release: unsafe fn(*mut ()),
    ) -> bool {
        // SAFETY: the running block is registered while it runs Python.
        let running = unsafe { (*self.thread_state()).exec_running };
        if running.is_null() {
            return false;
        }
        // SAFETY: the running context is live while it runs.
        unsafe { (*running).held.push((object, release)) };
        true
    }

    /// Forgets the innermost reference [`Self::hold_while_running`] recorded for the running
    /// execution: its call returned (the caller releases it itself).
    #[inline]
    pub fn unhold(&mut self) {
        // SAFETY: the running block is registered while it runs Python; a recorded hold means
        // the same context runs again when its call returns.
        unsafe {
            let running = (*self.thread_state()).exec_running;
            debug_assert!(!running.is_null(), "unhold outside a context");
            if let Some(running) = running.as_mut() {
                running.held.pop();
            }
        }
    }
}
