//! Thread states (docs/design/threads.md §3): one per OS thread that runs Python.
//!
//! The interpreter ([`VmThread`]) keeps the per-thread fields of the thread that runs Python
//! now where handlers, slow paths and machine code read them: the **active slot** (the
//! [`abi::Thread`] fields except `poll` and `recursion_limit`, the runtime's
//! [`objects::RtLocal`], and the VM fields listed in [`VmLocal`]). A [`ThreadState`] owns the
//! rest of its thread (value stack, bottom handled-exception entry, identity) and, while the
//! thread is parked, its copy of the slot. [`VmThread::switch_thread`] exchanges the two.
//!
//! While a thread is active, its saved copies hold nothing meaningful.
//!
//! [`VmThread`]: crate::state::VmThread
//! [`VmThread::switch_thread`]: crate::state::VmThread::switch_thread

use core::ptr::{self, NonNull, null, null_mut};
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::unix::thread::JoinHandleExt;
use std::sync::Arc;
use std::thread;

use abi::{FRAME_HEADER_SLOTS, Thread, Value};
use gc::Roots;
use objects::RtLocal;

use crate::gil::{self, Gil, WaitWord};
use crate::jit_api::JitThreadWords;
use crate::stack::StackRegion;
use crate::state::{ExcEntry, VmThread};
use crate::trace::TraceState;

/// The next thread serial: never reused, so a `_local` can key per-thread data by it.
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);

/// Native stack a thread keeps free below its recursion guard: room for the frames of the
/// guard's callers and the C library (at most a quarter of a small stack).
const NATIVE_RESERVE: usize = 256 << 10;

/// The recursion guard's budget on a native stack of `stack` bytes, at most `limit`.
const fn recursion_budget(stack: usize, limit: usize) -> usize {
    let reserve = if NATIVE_RESERVE < stack / 4 {
        NATIVE_RESERVE
    } else {
        stack / 4
    };
    let budget = stack - reserve;
    if budget < limit { budget } else { limit }
}

/// What a thread state was made for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadKind {
    /// The thread that created the interpreter: Python signal handlers run on it.
    Main,
    /// An OS thread started by [`spawn`].
    Spawned,
    /// A thread x2 did not start, attached through the C API (`PyGILState_Ensure`).
    Foreign,
}

/// Poll bits addressed to one thread rather than to the interpreter: a hand-off moves them
/// with their thread (docs/design/threads.md §4.3).
pub const THREAD_POLL_BITS: u32 = Thread::POLL_ASYNC_EXC;

/// The VM's per-thread fields of a parked thread; the running thread's live in the
/// interpreter (see the module docs).
pub struct VmLocal {
    /// Top of the handled-exception stack.
    pub(crate) exc_top: *const ExcEntry,
    /// Exception to raise at the next poll, or `None`.
    pub(crate) async_exc: Value,
    /// The exception the unwinder last chained, or `None`.
    pub(crate) last_annotated: Value,
    /// `sys.get_asyncgen_hooks()`: the first-iteration hook, `None` when unset.
    pub(crate) asyncgen_firstiter: Value,
    /// `sys.get_asyncgen_hooks()`: the finalizer hook, `None` when unset.
    pub(crate) asyncgen_finalizer: Value,
    /// The innermost driver's native-stack floor; null outside any driver.
    pub(crate) driver_native_sp: *const u8,
    /// Nested activations running while the JIT engine's recording is suspended.
    pub(crate) recording_suspended: u32,
    /// True while the `match` driver steps one instruction for a JIT trace.
    pub(crate) jit_stepping: bool,
    /// `--deopt-stress`'s xorshift state (never 0).
    pub(crate) deopt_rng: u64,
    /// `sys.settrace`/`sys.setprofile`/`sys.monitoring` state.
    pub(crate) trace: TraceState,
    /// True while this thread's `gc.collect()` runs: its collections are not reported to the
    /// collection hook and keep the JIT's trace constants alive.
    pub(crate) collections_suppressed: bool,
}

impl VmLocal {
    /// The fields of a thread that never ran: no exception, no hooks, no driver, no tracing;
    /// the deopt generator seeded from `deopt_seed`.
    const fn new(deopt_seed: u64) -> Self {
        Self {
            exc_top: null(),
            async_exc: Value::NONE,
            last_annotated: Value::NONE,
            asyncgen_firstiter: Value::NONE,
            asyncgen_finalizer: Value::NONE,
            driver_native_sp: null(),
            recording_suspended: 0,
            jit_stepping: false,
            deopt_rng: deopt_seed | 1,
            trace: TraceState::new(),
            collections_suppressed: false,
        }
    }

    /// Reports the heap values these fields hold.
    pub(crate) fn report(&self, roots: &mut Roots<'_>) {
        roots.values(&[
            self.async_exc,
            self.last_annotated,
            self.asyncgen_firstiter,
            self.asyncgen_finalizer,
        ]);
    }
}

/// One OS thread's interpreter state; see the module docs. Boxed and never moved while
/// registered.
pub struct ThreadState {
    /// The next registered state (newest first), null at the end.
    pub(crate) next: *mut Self,
    /// The previous registered state, null at the head.
    prev: *mut Self,
    /// What the state was made for.
    pub kind: ThreadKind,
    /// A number no other thread state of the process had or will have.
    serial: u64,
    /// The word the thread waits on in the runtime's blocking calls; a waker sets it to 1
    /// ([`crate::gil`]).
    pub(crate) wake: WaitWord,
    /// What [`spawn`]'s starter handed the thread, rooted until the thread starts.
    pub(crate) boot: [Value; 4],
    /// The thread's dict (CPython's `PyThreadState_GetDict`), `None` until first used.
    pub(crate) dict: Value,
    /// Values of the per-thread state keys by slot (`StateKey::is_per_thread`); `UNBOUND`
    /// where never set.
    pub(crate) states: Vec<Value>,
    /// The bottom entry of the thread's handled-exception stack.
    pub(crate) exc_bottom: ExcEntry,
    /// The thread's value stack.
    stack: StackRegion,
    /// The native stack base of the OS thread running it; 0 until one is bound.
    pub(crate) stack_base: usize,
    /// `_thread.get_ident()` of the OS thread running it (its `pthread_t`); 0 until one is
    /// bound.
    ident: u64,
    /// The kernel's id of the OS thread running it (`threading.get_native_id()`); 0 until one
    /// is bound.
    native_id: u64,
    /// While parked: the interpreter's [`Thread`] fields of this thread.
    pub(crate) saved_th: Thread,
    /// While parked: the runtime's per-thread part.
    pub(crate) saved_rt: RtLocal,
    /// While parked: the VM's per-thread fields.
    pub(crate) saved_vm: VmLocal,
    /// While parked: its poll bits ([`THREAD_POLL_BITS`]).
    pub(crate) saved_poll: u32,
    /// While parked: the JIT engine's per-thread words.
    pub(crate) jit_words: JitThreadWords,
    /// While parked: the lower end of the native-stack range a collection scans conservatively
    /// (the address of a `gc::NativeFloor` in a suspended frame); 0 when nothing is published.
    pub(crate) park_low: usize,
}

impl ThreadState {
    /// A state with a fresh value stack of `stack_bytes` usable bytes and no frame running,
    /// neither registered nor bound to an OS thread; its deopt generator is seeded from
    /// `deopt_seed`.
    pub fn new(stack_bytes: usize, deopt_seed: u64) -> io::Result<Box<Self>> {
        let stack = StackRegion::reserve(stack_bytes)?;
        let saved_th = fresh_thread(&stack);
        let mut state = Box::new(Self {
            next: null_mut(),
            prev: null_mut(),
            kind: ThreadKind::Spawned,
            serial: NEXT_SERIAL.fetch_add(1, Ordering::Relaxed),
            wake: WaitWord::new(),
            boot: [Value::NONE; 4],
            dict: Value::NONE,
            states: Vec::new(),
            exc_bottom: ExcEntry::unlinked(),
            stack,
            stack_base: 0,
            ident: 0,
            native_id: 0,
            saved_th,
            saved_rt: RtLocal::new_for_current_thread(0),
            saved_vm: VmLocal::new(deopt_seed),
            saved_poll: 0,
            jit_words: [0; 8],
            park_low: 0,
        });
        state.saved_vm.exc_top = &raw const state.exc_bottom;
        Ok(state)
    }

    /// A [`Thread`] for this state's value stack with no frame running: its base on the
    /// bottom sentinel frame.
    pub const fn fresh_thread(&self) -> Thread {
        fresh_thread(&self.stack)
    }

    /// Binds the state to the calling OS thread, which runs its Python from now on: records
    /// the thread's identity and native stack base, and anchors the native-recursion guard of
    /// its saved runtime part `native_stack_bytes` below the caller.
    pub fn bind_current_thread(&mut self, native_stack_bytes: usize) {
        // SAFETY: pthread_self has no preconditions.
        self.ident = raw_ident(unsafe { libc::pthread_self() });
        self.native_id = current_native_id();
        self.stack_base = gc::current_stack_base();
        self.saved_rt = RtLocal::new_for_current_thread(native_stack_bytes);
    }

    /// `_thread.get_ident()` of the OS thread bound to this state; 0 before one is bound.
    pub const fn ident(&self) -> u64 {
        self.ident
    }

    /// `threading.get_native_id()` of the OS thread bound to this state; 0 before one is
    /// bound.
    pub const fn native_id(&self) -> u64 {
        self.native_id
    }

    /// The next registered state (newest first), null at the end.
    pub const fn next(&self) -> *mut Self {
        self.next
    }

    /// While parked: the interpreter's [`Thread`] fields of this thread (stale while it is
    /// active).
    pub const fn parked_thread(&self) -> *const Thread {
        &raw const self.saved_th
    }

    /// The state's serial: unique in the process, never reused.
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// What the state was made for.
    pub const fn kind(&self) -> ThreadKind {
        self.kind
    }

    /// Reports the values the state holds outside its value stack and saved fields: its
    /// bottom handled exception, its boot values and its dict.
    pub(crate) fn report_own(&self, roots: &mut Roots<'_>) {
        roots.value(self.exc_bottom.value());
        roots.values(&self.boot);
        roots.value(self.dict);
        roots.values(&self.states);
    }
}

/// Threads waiting until another thread wakes them, by key: the address of what they wait
/// for (a lock, a queue, a thread handle). Changed only under the GIL.
#[derive(Default)]
pub struct ParkingLot {
    /// Waiters per key, oldest first.
    queues: HashMap<usize, VecDeque<NonNull<ThreadState>>>,
}

impl ParkingLot {
    /// Queues `state` on `key`.
    pub(crate) fn enqueue(&mut self, key: usize, state: NonNull<ThreadState>) {
        self.queues.entry(key).or_default().push_back(state);
    }

    /// Takes `state` off `key`'s queue if it is still there.
    pub(crate) fn remove(&mut self, key: usize, state: NonNull<ThreadState>) {
        if let Some(queue) = self.queues.get_mut(&key) {
            queue.retain(|&waiter| waiter != state);
            if queue.is_empty() {
                self.queues.remove(&key);
            }
        }
    }

    /// Takes the oldest waiter of `key`.
    pub(crate) fn pop(&mut self, key: usize) -> Option<NonNull<ThreadState>> {
        if self.queues.is_empty() {
            return None;
        }
        let queue = self.queues.get_mut(&key)?;
        let waiter = queue.pop_front();
        if queue.is_empty() {
            self.queues.remove(&key);
        }
        waiter
    }

    /// Takes every waiter of `key`.
    pub(crate) fn pop_all(&mut self, key: usize) -> VecDeque<NonNull<ThreadState>> {
        self.queues.remove(&key).unwrap_or_default()
    }
}

/// What a thread started by [`spawn`] runs once it holds the GIL: the interpreter and the
/// boot values its starter passed (the starter decides what they are).
pub type ThreadMain = fn(&mut VmThread, [Value; 4]);

/// What a new OS thread starts with.
struct Start {
    /// The interpreter.
    vm: *mut VmThread,
    /// The thread's registered state.
    state: NonNull<ThreadState>,
    /// The interpreter's GIL, kept alive as long as the thread lives.
    gil: Arc<Gil>,
    /// What the thread runs.
    main: ThreadMain,
    /// Native stack the thread's recursion guard allows.
    native_budget: usize,
}

// SAFETY: the new thread uses the pointers only while it holds the GIL, which orders every
// access to the interpreter and the thread state, and the interpreter outlives every thread
// that can still take its GIL (they hang once it finalizes, `Gil::take`).
unsafe impl Send for Start {}

/// Starts an OS thread with `stack_size` bytes of native stack that runs `main` with `boot`
/// once it holds the GIL, then ends ([`finish`]); returns its ident (its `pthread_t`).
///
/// The new
/// state is registered before this returns, so a collection scans its boot values.
pub fn spawn(
    vm: &mut VmThread,
    main: ThreadMain,
    boot: [Value; 4],
    stack_size: usize,
) -> io::Result<u64> {
    let config = *vm.config();
    let mut state = ThreadState::new(config.thread_stack_bytes, config.deopt_seed)?;
    state.boot = boot;
    let state = vm.register_thread(state);
    let start = Start {
        vm: ptr::from_mut(vm),
        state,
        gil: Arc::clone(vm.gil()),
        main,
        native_budget: recursion_budget(stack_size, config.native_stack_bytes),
    };
    match thread::Builder::new()
        .stack_size(stack_size)
        .spawn(move || run(start))
    {
        Ok(handle) => Ok(raw_ident(handle.as_pthread_t())),
        Err(error) => {
            // SAFETY: the state is registered and not active (this thread is).
            drop(unsafe { vm.threads_mut().unregister(state) });
            Err(error)
        }
    }
}

/// The body of a thread started by [`spawn`].
fn run(start: Start) {
    let Start {
        vm,
        state,
        gil,
        main,
        native_budget,
    } = start;
    gil::set_current_thread_state(state.as_ptr());
    gil.take(state.as_ptr());
    // SAFETY: the GIL is held, so this thread alone touches the interpreter and its state,
    // which is registered and parked.
    let vm = unsafe { &mut *vm };
    // SAFETY: as above.
    let boot = unsafe {
        (*state.as_ptr()).bind_current_thread(native_budget);
        vm.switch_thread(state);
        core::mem::replace(&mut (*state.as_ptr()).boot, [Value::NONE; 4])
    };
    main(vm, boot);
    finish(vm, state, &gil);
}

/// Adopts the calling OS thread, which x2 did not start, as a [`ThreadKind::Foreign`] thread
/// of `vm` (`PyGILState_Ensure`).
///
/// Makes its state, takes the GIL, binds and registers the
/// state and makes it active. Returns holding the GIL; [`finish`] ends the adoption.
///
/// # Safety
/// `vm` is live while the state stays registered and `gil` is its GIL; the calling thread
/// holds no GIL of `vm` and has no state registered in it.
pub unsafe fn adopt_foreign(vm: *mut VmThread, gil: &Arc<Gil>) -> io::Result<NonNull<ThreadState>> {
    // SAFETY: caller contract; the settings never change after start-up.
    let config = unsafe { VmThread::config_unlocked(vm) };
    let mut state = ThreadState::new(config.thread_stack_bytes, config.deopt_seed)?;
    state.kind = ThreadKind::Foreign;
    // The native budget is what is left of this thread's stack below the caller's frames.
    let here = ptr::from_ref(&state).addr();
    let native_budget = recursion_budget(
        here.saturating_sub(gc::current_stack_limit()),
        config.native_stack_bytes,
    );
    let state = NonNull::from(Box::leak(state));
    gil::set_current_thread_state(state.as_ptr());
    gil.take(state.as_ptr());
    // SAFETY: the GIL is held, so this thread alone touches the interpreter.
    let vm = unsafe { &mut *vm };
    // SAFETY: `state` came from `Box::leak` above and is not registered yet, so this thread
    // alone owns it; registering takes the box back without moving it.
    let state = unsafe {
        (*state.as_ptr()).bind_current_thread(native_budget);
        vm.register_thread(Box::from_raw(state.as_ptr()))
    };
    // SAFETY: the state is registered and not active.
    unsafe { vm.switch_thread(state) };
    Ok(state)
}

/// The end of a thread: its exit hooks run, its state leaves the active slot and the registry,
/// the GIL is released for good and the state freed.
pub fn finish(vm: &mut VmThread, state: NonNull<ThreadState>, gil: &Gil) {
    vm.run_thread_exit_hooks();
    let retired = vm.retire_thread(state);
    gil.release(state.as_ptr(), false);
    gil::set_current_thread_state(null_mut());
    drop(retired);
}

/// `_thread.get_ident()` of a pthread: the `pthread_t` as an integer.
#[cfg(target_os = "macos")]
const fn raw_ident(thread: libc::pthread_t) -> u64 {
    thread as u64
}

/// `_thread.get_ident()` of a pthread: the `pthread_t` as an integer.
#[cfg(target_os = "linux")]
const fn raw_ident(thread: libc::pthread_t) -> u64 {
    thread
}

/// `threading.get_native_id()` of the calling OS thread: its Mach thread id.
#[cfg(target_os = "macos")]
fn current_native_id() -> u64 {
    unsafe extern "C" {
        fn pthread_threadid_np(thread: *mut core::ffi::c_void, id: *mut u64) -> core::ffi::c_int;
    }
    let mut id = 0_u64;
    // SAFETY: null means the calling thread; `id` is writable.
    unsafe { pthread_threadid_np(null_mut(), &raw mut id) };
    id
}

/// `threading.get_native_id()` of the calling OS thread: its kernel thread id.
#[cfg(target_os = "linux")]
fn current_native_id() -> u64 {
    // SAFETY: `gettid` has no arguments and cannot fail.
    let id = unsafe { libc::syscall(libc::SYS_gettid) };
    id.unsigned_abs()
}

/// A thread for `stack` with no frame running. The bottom frame is a sentinel: four zero
/// header words (floats to the scanner) and no function, so its top is its base and the first
/// real frame goes right above it.
const fn fresh_thread(stack: &StackRegion) -> Thread {
    let mut th = Thread::new(stack.start(), stack.end());
    // SAFETY: the region holds far more than four slots.
    th.base = unsafe { stack.start().add(FRAME_HEADER_SLOTS) };
    th.high_water = th.base;
    th
}

/// The interpreter's thread states: a doubly linked list, newest first, plus the state whose
/// fields fill the active slot. Changed only by the thread running Python.
pub struct Threads {
    /// The newest registered state, null when none.
    head: *mut ThreadState,
    /// The state whose fields fill the active slot; null between a thread's final release and
    /// the next take.
    active: *mut ThreadState,
    /// The main thread's state.
    main: *mut ThreadState,
}

impl Threads {
    /// No thread states.
    pub const fn empty() -> Self {
        Self {
            head: null_mut(),
            active: null_mut(),
            main: null_mut(),
        }
    }

    /// The main thread's state (null before the interpreter registered it).
    pub const fn main(&self) -> *mut ThreadState {
        self.main
    }

    /// Records `state` as the main thread's.
    pub(crate) const fn set_main(&mut self, state: *mut ThreadState) {
        self.main = state;
    }

    /// Whether more than one state is registered.
    pub fn several(&self) -> bool {
        // SAFETY: a non-null head is a registered state.
        !self.head.is_null() && !unsafe { (*self.head).next }.is_null()
    }

    /// The newest registered state, null when none; follow `next` for the others.
    pub const fn head(&self) -> *mut ThreadState {
        self.head
    }

    /// The state whose fields fill the active slot (null when none does).
    pub const fn active(&self) -> *mut ThreadState {
        self.active
    }

    /// Records `state` as the one whose fields fill the active slot.
    pub(crate) const fn set_active(&mut self, state: *mut ThreadState) {
        self.active = state;
    }

    /// Links `state` at the head: it is scanned by every collection from now on, and owned by
    /// the registry until [`Self::unregister`] or the interpreter's end.
    pub fn register(&mut self, state: Box<ThreadState>) -> NonNull<ThreadState> {
        // The registry owns the allocation until `unregister` or `drop` turns it back into the
        // box.
        let state = NonNull::from(Box::leak(state));
        // SAFETY: nothing else refers to the state yet; the old head, if any, is a registered
        // state.
        unsafe {
            (*state.as_ptr()).next = self.head;
            (*state.as_ptr()).prev = null_mut();
            if !self.head.is_null() {
                (*self.head).prev = state.as_ptr();
            }
        }
        self.head = state.as_ptr();
        state
    }

    /// Unlinks `state` and hands its box back.
    ///
    /// # Safety
    /// `state` is registered here and is not the active state.
    pub unsafe fn unregister(&mut self, state: NonNull<ThreadState>) -> Box<ThreadState> {
        debug_assert!(
            state.as_ptr() != self.active,
            "unregistering the active thread"
        );
        // SAFETY: `state` and its neighbours are registered states (caller contract).
        unsafe {
            let (prev, next) = ((*state.as_ptr()).prev, (*state.as_ptr()).next);
            if prev.is_null() {
                self.head = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            (*state.as_ptr()).next = null_mut();
            (*state.as_ptr()).prev = null_mut();
            Box::from_raw(state.as_ptr())
        }
    }
}

impl Drop for Threads {
    /// Frees the registered states whose threads no longer run (the interpreter's end, after
    /// its heap): the main thread's and those never bound. A state still bound to another OS
    /// thread (a daemon thread, blocked or hanging in the GIL) stays allocated: its thread may
    /// still read its wait word.
    fn drop(&mut self) {
        let mut state = self.head;
        while !state.is_null() {
            // SAFETY: registered states came from `Box::into_raw`; each is freed once, here,
            // or left to its thread.
            unsafe {
                let next = (*state).next;
                if (*state).kind == ThreadKind::Main || (*state).ident == 0 {
                    drop(Box::from_raw(state));
                }
                state = next;
            }
        }
        self.head = null_mut();
        self.active = null_mut();
        self.main = null_mut();
    }
}
