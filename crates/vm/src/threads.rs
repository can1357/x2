//! Thread states (docs/design/threads.md §3): one per OS thread that runs Python.
//!
//! A registered box holds the thread's execution context at its permanent address.
//! The interpreter's registry tracks these blocks; a GIL hand-off never moves their fields.

use core::cell::{Cell, UnsafeCell};
use core::mem::replace;
use core::ptr::{self, NonNull, null, null_mut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::collections::{HashMap, VecDeque};
use std::io;
#[cfg(all(unix, not(target_os = "emscripten")))]
use std::os::unix::thread::JoinHandleExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::sync::{Arc, Mutex, PoisonError};
#[cfg(not(target_os = "emscripten"))]
use std::thread;

use abi::{FRAME_HEADER_SLOTS, Thread, Value};
use gc::Roots;

use crate::exec::ExecContext;
use crate::gil::{self, Gil, WaitWord};
use crate::stack::{StackPool, StackRegion};
use crate::state::{ExcEntry, Interpreter, THREAD_STACK_BYTES, VmThread};
use crate::trace::TraceState;

/// The next thread serial: never reused, so a `_local` can key per-thread data by it.
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);

/// Native stack a thread keeps free below its recursion guard: room for the frames of the
/// guard's callers and the C library (at most a quarter of a small stack).
const NATIVE_RESERVE: usize = 256 << 10;

/// The recursion guard's budget on a native stack of `stack` bytes, at most `limit`.
pub(crate) const fn recursion_budget(stack: usize, limit: usize) -> usize {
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

/// What exception a cross-thread stop request raises at the next poll (ADR 0194, ADR 0206).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum StopKind {
    /// `SystemExit(1)` (`Worker.terminate`, ADR 0194); stays active until removed.
    SystemExit = 0,
    /// `KeyboardInterrupt()` (`_x2.interrupt`, ADR 0206); consumed when raised.
    KeyboardInterrupt = 1,
}

/// Shared flag and lazy OS wake-up pipe for a cross-thread stop request (ADR 0194, ADR 0206).
///
/// The signaller calls [`Self::trigger`], which marks the request pending, writes a byte if
/// the target opened a wake-up pipe, and signals the target thread if it armed a kick. The
/// target checks [`Self::is_pending`] in polls and [`VmThread::park`], consumes one-shot
/// stops with [`Self::take`] (draining the pipe), opens the pipe lazily only before blocking
/// POSIX syscalls ([`Self::wake_fd`]), and arms a kick ([`Self::arm_kick`]) around blocking
/// calls that only `EINTR` ends (ADR 0209).
#[derive(Debug)]
pub struct StopSignal {
    kind: StopKind,
    pending: AtomicBool,
    #[cfg(all(unix, not(target_os = "emscripten")))]
    pipe: Mutex<Option<[libc::c_int; 2]>>,
    /// The armed target thread and whether it was signalled since it armed.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    kick: Mutex<Kick>,
}

/// The thread [`StopSignal::trigger`] signals with `pal::signal::kick::SIGNAL` (ADR 0209).
#[cfg(all(unix, not(target_os = "emscripten")))]
#[derive(Debug)]
struct Kick {
    /// Set while the target blocks where `EINTR` ends the wait; it disarms under the lock
    /// before its thread can end, so a held lock keeps the handle valid.
    target: Option<pal::signal::kick::Target>,
    /// A signal went to `target` since it armed.
    sent: bool,
}

impl StopSignal {
    /// Creates an untriggered stop signal of `kind`.
    #[must_use]
    pub const fn new(kind: StopKind) -> Self {
        Self {
            kind,
            pending: AtomicBool::new(false),
            #[cfg(all(unix, not(target_os = "emscripten")))]
            pipe: Mutex::new(None),
            #[cfg(all(unix, not(target_os = "emscripten")))]
            kick: Mutex::new(Kick {
                target: None,
                sent: false,
            }),
        }
    }

    /// The exception kind this stop signal delivers.
    #[must_use]
    pub const fn kind(&self) -> StopKind {
        self.kind
    }

    /// Whether the stop request is currently pending.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    /// Marks the stop request pending, wakes any blocking POSIX syscall watching its pipe and
    /// signals an armed target, again about every 50 ms while it stays armed and the stop
    /// pending (ADR 0209).
    pub fn trigger(self: &Arc<Self>) {
        #[cfg(all(unix, not(target_os = "emscripten")))]
        {
            {
                let guard = self.pipe.lock().unwrap_or_else(PoisonError::into_inner);
                self.pending.store(true, Ordering::Release);
                if let Some([_, write_fd]) = *guard {
                    write_wake_byte(write_fd);
                }
            }
            if self.kick() {
                kicker::watch(self);
            }
        }
        #[cfg(not(all(unix, not(target_os = "emscripten"))))]
        {
            self.pending.store(true, Ordering::Release);
        }
    }

    /// Consumes a pending one-shot stop (draining its pipe) or reports a sticky stop.
    pub fn take(&self) -> bool {
        if !self.pending.load(Ordering::Acquire) {
            return false;
        }
        if self.kind == StopKind::SystemExit {
            return true;
        }
        #[cfg(all(unix, not(target_os = "emscripten")))]
        {
            let guard = self.pipe.lock().unwrap_or_else(PoisonError::into_inner);
            if self.pending.swap(false, Ordering::AcqRel) {
                if let Some([read_fd, _]) = *guard {
                    drain_wake_pipe(read_fd);
                }
                return true;
            }
            false
        }
        #[cfg(not(all(unix, not(target_os = "emscripten"))))]
        {
            self.pending.swap(false, Ordering::AcqRel)
        }
    }

    /// Returns the read end of the lazy non-blocking, close-on-exec wake-up pipe, creating it
    /// on first use. Returns `None` if the pipe cannot be created (e.g. descriptor limit).
    #[cfg(all(unix, not(target_os = "emscripten")))]
    pub fn wake_fd(&self) -> Option<libc::c_int> {
        let mut guard = self.pipe.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some([read_fd, _]) = *guard {
            return Some(read_fd);
        }
        let pair = open_wake_pipe()?;
        if self.pending.load(Ordering::Acquire) {
            write_wake_byte(pair[1]);
        }
        *guard = Some(pair);
        Some(pair[0])
    }

    /// Lets [`Self::trigger`] signal the calling thread until [`Self::disarm_kick`], so a
    /// blocking system call it makes fails with `EINTR` (ADR 0209). A stop already pending is
    /// signalled from the next resend.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    pub fn arm_kick(self: &Arc<Self>) {
        self.kick.lock().unwrap_or_else(PoisonError::into_inner).target =
            Some(pal::signal::kick::Target::current());
        if self.is_pending() {
            kicker::watch(self);
        }
    }

    /// Ends [`Self::arm_kick`]; called by the armed thread.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    pub fn disarm_kick(&self) {
        let mut kick = self.kick.lock().unwrap_or_else(PoisonError::into_inner);
        kick.target = None;
        if replace(&mut kick.sent, false) {
            pal::signal::kick::forget_current();
        }
    }

    /// Signals the armed target, if any; whether there was one.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    fn kick(&self) -> bool {
        let mut kick = self.kick.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(target) = kick.target else {
            return false;
        };
        // SAFETY: the target disarms under this lock before its thread can end.
        if unsafe { pal::signal::kick::send(target) } {
            kick.sent = true;
        }
        true
    }

    /// Drains any unread wake bytes when no stop is pending.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    pub fn drain_if_idle(&self) {
        let guard = self.pipe.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.pending.load(Ordering::Acquire)
            && let Some([read_fd, _]) = *guard
        {
            drain_wake_pipe(read_fd);
        }
    }
}

#[cfg(all(unix, not(target_os = "emscripten")))]
impl Drop for StopSignal {
    fn drop(&mut self) {
        if let Some([read_fd, write_fd]) =
            *self.pipe.get_mut().unwrap_or_else(PoisonError::into_inner)
        {
            // SAFETY: this signal owns both descriptors and no holder remains on drop.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
        }
    }
}

/// Resends the kicks of pending stops whose targets stay armed (ADR 0209), from one thread
/// started on first use.
#[cfg(all(unix, not(target_os = "emscripten")))]
mod kicker {
    use core::ptr::null_mut;
    use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use core::time::Duration;
    use std::sync::{Arc, Condvar, Mutex, Once, PoisonError};
    use std::thread;

    use super::StopSignal;

    /// How often a pending stop signals its armed target again: a signal that arrives just
    /// before the target blocks does not end the wait.
    const INTERVAL: Duration = Duration::from_millis(50);

    struct Kicker {
        /// Triggered stops that had an armed target when last signalled.
        watched: Mutex<Vec<Arc<StopSignal>>>,
        /// Notified when `watched` stops being empty.
        more: Condvar,
        /// The kicker thread started; without it only each trigger's first signal goes out.
        running: AtomicBool,
    }

    /// The process's kicker; null before first use and in a forked child, whose kicker
    /// thread did not survive the fork.
    static KICKER: AtomicPtr<Kicker> = AtomicPtr::new(null_mut());

    /// Resends `stop`'s kick from the kicker thread until it is consumed or disarmed.
    pub(super) fn watch(stop: &Arc<StopSignal>) {
        let kicker = kicker();
        if !kicker.running.load(Ordering::Acquire) {
            return;
        }
        let mut watched = kicker.watched.lock().unwrap_or_else(PoisonError::into_inner);
        if watched.iter().any(|known| Arc::ptr_eq(known, stop)) {
            return;
        }
        watched.push(Arc::clone(stop));
        if watched.len() == 1 {
            kicker.more.notify_one();
        }
    }

    fn kicker() -> &'static Kicker {
        let current = KICKER.load(Ordering::Acquire);
        if !current.is_null() {
            // SAFETY: published kickers are never freed.
            return unsafe { &*current };
        }
        static AT_FORK: Once = Once::new();
        AT_FORK.call_once(|| {
            // SAFETY: registers a handler that only stores an atomic.
            unsafe { libc::pthread_atfork(None, None, Some(forget)) };
        });
        let fresh = Box::into_raw(Box::new(Kicker {
            watched: Mutex::new(Vec::new()),
            more: Condvar::new(),
            running: AtomicBool::new(true),
        }));
        match KICKER.compare_exchange(null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                // SAFETY: published above and never freed: the kicker thread runs forever.
                let kicker: &'static Kicker = unsafe { &*fresh };
                let started = thread::Builder::new()
                    .name("x2-interrupt-kick".into())
                    .spawn(move || run(kicker));
                if started.is_err() {
                    kicker.running.store(false, Ordering::Release);
                }
                kicker
            }
            Err(existing) => {
                // SAFETY: `fresh` was never published.
                drop(unsafe { Box::from_raw(fresh) });
                // SAFETY: published kickers are never freed.
                unsafe { &*existing }
            }
        }
    }

    /// `pthread_atfork` child handler: the next [`watch`] starts a new kicker.
    extern "C" fn forget() {
        KICKER.store(null_mut(), Ordering::Relaxed);
    }

    fn run(kicker: &'static Kicker) {
        let mut watched = kicker.watched.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            while watched.is_empty() {
                watched = kicker
                    .more
                    .wait(watched)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            watched = kicker
                .more
                .wait_timeout(watched, INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            watched.retain(|stop| stop.is_pending() && stop.kick());
        }
    }
}

/// Opens a non-blocking, close-on-exec pipe for waking blocking POSIX syscalls.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn open_wake_pipe() -> Option<[libc::c_int; 2]> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` is writable two-element storage.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return None;
    }
    for fd in fds {
        // SAFETY: `fd` is an open pipe descriptor; scalar fcntl commands only.
        let ok = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            let cloexec = flags >= 0 && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == 0;
            let status = libc::fcntl(fd, libc::F_GETFL);
            let nonblock =
                status >= 0 && libc::fcntl(fd, libc::F_SETFL, status | libc::O_NONBLOCK) == 0;
            cloexec && nonblock
        };
        if !ok {
            // SAFETY: both descriptors were opened above and have not been closed.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return None;
        }
    }
    Some(fds)
}

/// Writes one wake byte to a non-blocking pipe; ignores a full pipe (`EAGAIN`).
#[cfg(all(unix, not(target_os = "emscripten")))]
fn write_wake_byte(write_fd: libc::c_int) {
    let byte = 1_u8;
    loop {
        // SAFETY: one readable byte and an open descriptor protected by `StopSignal::pipe`.
        if unsafe { libc::write(write_fd, (&raw const byte).cast(), 1) } >= 0 {
            break;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

/// Drains all buffered bytes from a non-blocking wake pipe.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn drain_wake_pipe(read_fd: libc::c_int) {
    let mut buf = [0_u8; 64];
    loop {
        // SAFETY: `buf` is writable storage and `read_fd` is protected by `StopSignal::pipe`.
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            continue;
        }
        if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

/// VM fields that belong to one executing or parked thread.
#[repr(C)]
pub struct VmLocal {
    /// Top of the handled-exception stack.
    pub(crate) exc_top: Cell<*const ExcEntry>,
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
    /// Cross-thread stop requests installed on this thread, indexed by [`StopKind`]
    /// (`Worker.terminate`, ADR 0194; `_x2.interrupt`, ADR 0206).
    pub(crate) stop: [Option<Arc<StopSignal>>; 2],
    /// This thread's JavaScript host, `UNBOUND` before its first use: the value of the
    /// per-thread `js.host` state (which roots it), one load away (`js_runtime::host`).
    pub(crate) js_host: Cell<Value>,
}

impl VmLocal {
    /// The fields of a thread that never ran: no exception, no hooks, no driver, no tracing;
    /// the deopt generator seeded from `deopt_seed`.
    pub(crate) const fn new(deopt_seed: u64) -> Self {
        Self {
            exc_top: Cell::new(null()),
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
            stop: [const { None }; 2],
            js_host: Cell::new(Value::UNBOUND),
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

/// The most free thread value stacks the process keeps for reuse: a program that starts a
/// thread per task (a `ThreadingHTTPServer`'s connection, a `Thread(...).start()` loop) maps,
/// guards and unmaps no value stack per thread, only per peak of concurrent threads above this.
///
/// Native hosts keep up to 256 MiB of address space, each region keeping at most
/// `stack::POOL_RESIDENT_BYTES` resident.
#[cfg(not(target_os = "emscripten"))]
const THREAD_STACK_POOL_REGIONS: usize = 16;

/// Browser linear memory cannot decommit unused pages, so retain only one free stack.
#[cfg(target_os = "emscripten")]
const THREAD_STACK_POOL_REGIONS: usize = 1;

/// The free value stacks of ended threads with the default size ([`THREAD_STACK_BYTES`]);
/// other sizes are mapped and unmapped per thread.
static THREAD_STACKS: StackPool = StackPool::new(THREAD_STACK_BYTES, THREAD_STACK_POOL_REGIONS);

/// Opaque native data and the destructor owning it.
type CapiThreadData = (*mut (), unsafe fn(*mut ()));

/// One OS thread's interpreter state: boxed and never moved while registered.
pub struct ThreadState {
    // Drop the timer (and join its poll-word writer) before dropping the execution block.
    pub(crate) cpu_sampler: Option<Box<crate::cpu_profile::Sampler>>,
    pub(crate) stack_sampler: Option<Box<crate::stack_sampler::StackSampler>>,
    context: UnsafeCell<VmThread>,
    /// The next registered state; null at the end.
    pub(crate) next: AtomicPtr<Self>,
    /// A native component owned by this block and released with it.
    capi: Cell<Option<CapiThreadData>>,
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
    /// The thread's value stack; `None` once given back to [`THREAD_STACKS`]
    /// ([`Self::recycle_stack`]).
    stack: Option<StackRegion>,
    /// The native stack base of the OS thread running it; 0 until one is bound.
    pub(crate) stack_base: usize,
    /// `_thread.get_ident()` of the OS thread running it ([`current_ident`]); 0 until one is
    /// bound.
    ident: AtomicU64,
    /// The kernel's id of the OS thread running it (`threading.get_native_id()`); 0 until one
    /// is bound.
    native_id: u64,
    /// While parked: the lower end of the native-stack range a collection scans conservatively
    /// (the address of a `gc::NativeFloor` in a suspended frame); 0 when nothing is published.
    pub(crate) park_low: usize,
    /// The execution context whose execution runs on this block (ADR 0179); null while the
    /// thread's own execution runs.
    pub(crate) exec_running: *mut ExecContext,
    /// The newest execution context suspended on this block, null when none; the others
    /// follow through their links. Every collection scans them.
    pub(crate) exec_suspended: *mut ExecContext,
}

impl ThreadState {
    /// Allocates a value stack and placed thread block for `interpreter`.
    ///
    /// # Safety
    /// `interpreter` stays live while the caller can run Python on the returned context.
    pub(crate) unsafe fn new(
        interpreter: NonNull<Interpreter>,
        stack_bytes: usize,
    ) -> io::Result<Box<Self>> {
        let stack = if stack_bytes == THREAD_STACK_BYTES {
            THREAD_STACKS.take()?
        } else {
            StackRegion::reserve(stack_bytes)?
        };
        // SAFETY: the caller guarantees a live interpreter.
        let ctx = unsafe { VmThread::new_context(fresh_thread(&stack), interpreter) };
        let mut state = Box::new(Self {
            next: AtomicPtr::new(null_mut()),
            prev: null_mut(),
            cpu_sampler: None,
            stack_sampler: None,
            context: UnsafeCell::new(ctx),
            capi: Cell::new(None),
            kind: ThreadKind::Spawned,
            serial: NEXT_SERIAL.fetch_add(1, Ordering::Relaxed),
            wake: WaitWord::new(),
            boot: [Value::NONE; 4],
            dict: Value::NONE,
            states: Vec::new(),
            exc_bottom: ExcEntry::unlinked(),
            stack: Some(stack),
            stack_base: 0,
            ident: AtomicU64::new(0),
            native_id: 0,
            park_low: 0,
            exec_running: null_mut(),
            exec_suspended: null_mut(),
        });
        // SAFETY: the fresh box is placed, and only this constructor can access it.
        unsafe { VmThread::link_context(state.context.get(), &raw mut *state) };
        Ok(state)
    }

    /// Gives the value stack of this retired block back to [`THREAD_STACKS`] for the next
    /// thread, when it has the pooled size; otherwise it stays and is unmapped with the block.
    ///
    /// The slots its executions may have written lie below its high-water mark plus the JIT's
    /// `margin` while its own execution's fields are current, anywhere in it otherwise (as for
    /// an execution context's stack, `ExecContext::release_stack`; vm.md "Value stack").
    ///
    /// # Safety
    /// The block was retired ([`VmThread::retire_thread`]: its frames are detached, so nothing
    /// refers to its slots) and nothing runs on it again; the caller holds the GIL, which orders
    /// the pool against `fork` (its lock is never held across one).
    pub(crate) unsafe fn recycle_stack(&mut self, margin: usize) {
        let Some(stack) = self.stack.take_if(|stack| {
            stack.end().addr() - stack.start().addr() == THREAD_STACK_BYTES
        }) else {
            return;
        };
        let th = self.context.get_mut().rt.thread();
        let dirty_end = if th.stack_start == stack.start() {
            th.high_water.wrapping_add(margin).min(stack.end())
        } else {
            stack.end()
        };
        // SAFETY: the caller contract; the slots at or above `dirty_end` hold zero bits or
        // `None` (rule F1).
        unsafe { THREAD_STACKS.give_back(stack, dirty_end) };
    }

    /// The raw execution context of a placed block.
    ///
    /// # Safety
    /// `state` must be live. Executing the context requires holding its interpreter's GIL.
    pub const unsafe fn context(state: *const Self) -> *mut VmThread {
        // SAFETY: the caller guarantees a live state; this does not borrow the context.
        unsafe { UnsafeCell::raw_get(&raw const (*state).context) }
    }

    /// The ABI state of this block, including when it is parked.
    pub const fn thread(&self) -> *const Thread {
        // SAFETY: the context lives in this block; return a raw field pointer, not a borrow.
        unsafe { &raw const (*self.context.get()).rt.th }
    }

    /// The native stack base (its highest address, exclusive) of the OS thread bound to this
    /// state; 0 before one is bound. A crash report bounds its frame-pointer walk with it.
    pub const fn native_stack_base(&self) -> usize {
        self.stack_base
    }

    /// Native stack floor published when this block released the GIL.
    pub const fn parked_native_floor(&self) -> usize {
        self.park_low
    }

    /// Interrupts this block's blocking wait with a pending signal.
    pub fn wake_signal(&self) {
        gil::wake_signal(&self.wake);
        // A JS host on the main thread waits on the default libuv loop, not on its word.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        crate::js_runtime::event_loop::wake_for_signal();
    }

    /// The C API's optional thread-local companion.
    pub fn capi_thread_data(&self) -> *mut () {
        self.capi.get().map_or(null_mut(), |(data, _)| data)
    }

    /// Installs the C API's thread-local companion; its destructor runs with the block's.
    ///
    /// # Safety
    /// Call once under the GIL. `drop_data` can run without the GIL, and must not touch
    /// interpreter or heap state; it owns and releases `data`.
    pub unsafe fn set_capi_thread_data(&self, data: *mut (), drop_data: unsafe fn(*mut ())) {
        assert!(self.capi.get().is_none());
        self.capi.set(Some((data, drop_data)));
    }

    /// Binds the state to the calling OS thread, which runs its Python from now on: records
    /// the thread's identity and native stack base, and anchors the native-recursion guard of
    /// its runtime `native_stack_bytes` below the caller.
    pub fn bind_current_thread(&mut self, native_stack_bytes: usize) {
        let ident = current_ident();
        self.native_id = current_native_id();
        self.stack_base = gc::current_stack_base();
        #[cfg(target_os = "emscripten")]
        let native_stack_bytes = {
            let here = core::hint::black_box(&raw const ident).addr();
            recursion_budget(
                here.saturating_sub(gc::current_stack_limit()),
                native_stack_bytes,
            )
        };
        self.context
            .get_mut()
            .rt
            .bind_current_thread(native_stack_bytes);
        self.ident.store(ident, Ordering::Release);
    }

    /// Makes the fork survivor main and refreshes the native ID, keeping its stack mapping.
    pub(crate) fn promote_main_after_fork(&mut self) {
        self.kind = ThreadKind::Main;
        self.native_id = current_native_id();
    }

    /// `_thread.get_ident()` of the OS thread bound to this state; 0 before one is bound.
    pub fn ident(&self) -> u64 {
        self.ident.load(Ordering::Acquire)
    }

    /// `threading.get_native_id()` of the OS thread bound to this state; 0 before one is
    /// bound.
    pub const fn native_id(&self) -> u64 {
        self.native_id
    }

    /// The next registered state (newest first), null at the end.
    pub fn next(&self) -> *mut Self {
        self.next.load(Ordering::Acquire)
    }

    /// The state's serial: unique in the process, never reused.
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// What the state was made for.
    pub const fn kind(&self) -> ThreadKind {
        self.kind
    }

    /// Reports the values the state holds outside its value stack and ABI/VM fields: its
    /// bottom handled exception, its boot values and its dict.
    pub(crate) fn report_own(&self, roots: &mut Roots<'_>) {
        roots.value(self.exc_bottom.value());
        roots.values(&self.boot);
        roots.value(self.dict);
        roots.values(&self.states);
    }

    /// Reports what the execution contexts of this block hold (ADR 0179): every suspended
    /// one's value stack, saved fields and spilled native-stack copy, and the bottom
    /// handled-exception entry of the running one. `margin` is
    /// [`crate::frame::report_stack`]'s.
    ///
    /// # Safety
    /// The block is registered and a collection is reporting roots: nothing runs on it.
    pub(crate) unsafe fn report_contexts(
        &self,
        roots: &mut Roots<'_>,
        margin: usize,
        js_liveness: bool,
    ) {
        if !self.exec_running.is_null() {
            // SAFETY: the running context stays live while it runs (caller contract).
            roots.value(unsafe { (*self.exec_running).bottom_handled() });
        }
        let mut context = self.exec_suspended;
        while !context.is_null() {
            // SAFETY: linked contexts stay live and suspended while linked.
            unsafe {
                (*context).report(roots, margin, js_liveness);
                context = (*context).next_suspended();
            }
        }
    }

    /// Ends the liveness of the frame objects of the frames this block's execution contexts
    /// still hold (ADR 0179), before the block leaves the registry and orphans them: those
    /// frames never run again, and their value stacks are unmapped when their owners free
    /// the contexts.
    ///
    /// # Safety
    /// Under the GIL, with the block registered; `rt` is the interpreter's running runtime.
    pub(crate) unsafe fn detach_context_frames(&mut self, rt: &mut objects::Rt) {
        let mut context = self.exec_suspended;
        while !context.is_null() {
            // SAFETY: linked contexts stay live while linked (caller contract).
            unsafe {
                if let Some(range) = (*context).own_stack() {
                    crate::traceback::detach_frame_objects(rt, &mut self.states, range);
                }
                context = (*context).next_suspended();
            }
        }
        if !self.exec_running.is_null() {
            // SAFETY: as above.
            if let Some(range) = unsafe { (*self.exec_running).own_stack() } {
                crate::traceback::detach_frame_objects(rt, &mut self.states, range);
            }
        }
    }

    /// Detaches every execution context of this block, which leaves the registry (its thread
    /// ended): they cannot run again, and their owners free them later. Those holding a
    /// suspended execution on their own value stack join `orphans` (`None` at the
    /// interpreter's end), which every collection still reports.
    ///
    /// # Safety
    /// Under the GIL; the contexts linked here and on `orphans` are live.
    unsafe fn orphan_contexts(&mut self, mut orphans: Option<&mut *mut ExecContext>) {
        let mut context = replace(&mut self.exec_suspended, null_mut());
        while !context.is_null() {
            // SAFETY: caller contract.
            unsafe {
                let next = (*context).next_suspended();
                (*context).orphan(orphans.as_deref_mut());
                context = next;
            }
        }
        let running = replace(&mut self.exec_running, null_mut());
        if !running.is_null() {
            // SAFETY: caller contract.
            unsafe { (*running).orphan(None) };
        }
    }
}

impl Drop for ThreadState {
    fn drop(&mut self) {
        if let Some((data, drop_data)) = self.capi.get() {
            // SAFETY: installation transferred ownership of this data to the block.
            unsafe { drop_data(data) };
        }
    }
}

/// Guards asynchronous registry snapshots against reclamation of thread blocks.
pub struct ThreadReaders;

static READERS: AtomicUsize = AtomicUsize::new(0);

impl ThreadReaders {
    /// Begins a snapshot before loading a published registry or thread pointer.
    pub fn enter() -> Self {
        READERS.fetch_add(1, Ordering::SeqCst);
        Self
    }

    /// Waits for readers that could still use an unpublished pointer.
    pub fn synchronize() {
        core::sync::atomic::fence(Ordering::SeqCst);
        while READERS.load(Ordering::SeqCst) != 0 {
            core::hint::spin_loop();
        }
    }

    /// In the child of fork other OS threads and their readers no longer exist.
    pub(crate) fn after_fork_child() {
        READERS.store(0, Ordering::SeqCst);
    }
}

impl Drop for ThreadReaders {
    fn drop(&mut self) {
        READERS.fetch_sub(1, Ordering::SeqCst);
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
#[cfg(not(target_os = "emscripten"))]
struct Start {
    /// The thread's registered state.
    state: NonNull<ThreadState>,
    /// The interpreter's GIL, kept alive as long as the thread lives.
    gil: Arc<Gil>,
    /// What the thread runs.
    main: ThreadMain,
    /// Native stack the thread's recursion guard allows.
    native_budget: usize,
    /// The starter's directory state, which the thread may share (ADR 0208).
    #[cfg(unix)]
    directory: crate::os_state::Inherited,
}

// SAFETY: the new thread uses the pointers only while it holds the GIL, which orders every
// access to the interpreter and the thread state, and the interpreter outlives every thread
// that can still take its GIL (they hang once it finalizes, `Gil::take`).
#[cfg(not(target_os = "emscripten"))]
unsafe impl Send for Start {}

/// Starts an OS thread with `stack_size` bytes of native stack that runs `main` with `boot`
/// once it holds the GIL, then ends ([`finish`]); returns its ident ([`current_ident`]).
///
/// The new state is registered before this returns, so a collection scans its boot values.
#[cfg(not(target_os = "emscripten"))]
pub fn spawn(
    vm: &mut VmThread,
    main: ThreadMain,
    boot: [Value; 4],
    stack_size: usize,
) -> io::Result<u64> {
    let config = *vm.config();
    let mut state = vm.new_thread_state(config.thread_stack_bytes)?;
    state.boot = boot;
    let state = vm.register_thread(state);
    let start = Start {
        state,
        gil: Arc::clone(vm.gil()),
        main,
        native_budget: recursion_budget(stack_size, config.native_stack_bytes),
        #[cfg(unix)]
        directory: crate::os_state::inherited(),
    };
    match thread::Builder::new()
        .stack_size(stack_size)
        .spawn(move || run(start))
    {
        // Dropping the join handle detaches the thread (`pthread_detach`, `CloseHandle` on
        // Windows): `_thread` joins through the thread's own completion, not the OS.
        Ok(handle) => Ok(spawned_ident(&handle)),
        Err(error) => {
            // SAFETY: the state is registered and not active (this thread is).
            drop(unsafe { vm.threads_mut().unregister(state) });
            Err(error)
        }
    }
}

/// Browser builds do not support spawning OS threads.
#[cfg(target_os = "emscripten")]
pub fn spawn(_: &mut VmThread, _: ThreadMain, _: [Value; 4], _: usize) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "OS threads are unavailable in the browser",
    ))
}

/// The body of a thread started by [`spawn`].
#[cfg(not(target_os = "emscripten"))]
fn run(start: Start) {
    let Start {
        state,
        gil,
        main,
        native_budget,
        #[cfg(unix)]
        directory,
    } = start;
    #[cfg(unix)]
    crate::os_state::start_thread(directory);
    gil::set_current_thread_state(state.as_ptr());
    gil.take(state.as_ptr());
    // SAFETY: this thread owns the GIL, and its block was registered by the starter.
    let (vm, boot) = unsafe {
        (*state.as_ptr()).bind_current_thread(native_budget);
        let vm = &mut *VmThread::activate_thread(state);
        let boot = core::mem::replace(&mut (*state.as_ptr()).boot, [Value::NONE; 4]);
        (vm, boot)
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
/// `vm` stays live while the new state is registered and `gil` is its GIL. The calling
/// thread holds no GIL; any earlier attachment on this OS thread is parked.
pub unsafe fn adopt_foreign(
    vm: *mut Interpreter,
    gil: &Arc<Gil>,
) -> io::Result<NonNull<ThreadState>> {
    // SAFETY: caller contract keeps the interpreter live.
    let (thread_stack_bytes, native_stack_bytes) =
        unsafe { VmThread::thread_stack_limits_unlocked(vm) };
    // SAFETY: the caller supplies a live interpreter.
    let mut state = unsafe { ThreadState::new(NonNull::new_unchecked(vm), thread_stack_bytes) }?;
    state.kind = ThreadKind::Foreign;
    // The native budget is what is left of this thread's stack below the caller's frames.
    let here = ptr::from_ref(&state).addr();
    let native_budget = recursion_budget(
        here.saturating_sub(gc::current_stack_limit()),
        native_stack_bytes,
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
    unsafe { VmThread::activate_thread(state) };
    Ok(state)
}

/// The end of a thread: its exit hooks run, its block leaves the registry,
/// the GIL is released for good and the state freed.
pub fn finish(vm: &mut VmThread, state: NonNull<ThreadState>, gil: &Gil) {
    finalize_dropped_contexts(vm, state);
    vm.run_thread_exit_hooks();
    let margin = vm.jit_engine_ptr().map_or(0, |engine| {
        // SAFETY: a registered engine lives as long as this interpreter.
        unsafe { engine.as_ref() }.stack_margin()
    });
    let mut retired = vm.retire_thread(state);
    // SAFETY: the block is retired, nothing runs on it again, and this thread holds the GIL.
    unsafe { retired.recycle_stack(margin) };
    gil.release(state.as_ptr(), false);
    gil::set_current_thread_state(null_mut());
    drop(retired);
}

/// Passes of [`finalize_dropped_contexts`]: a finalizer may suspend new executions.
const THREAD_END_COLLECTIONS: usize = 2;

/// The thread of `state` ends with executions suspended on it (ADR 0179): collects, at most
/// [`THREAD_END_COLLECTIONS`] times, and services the collector queues, so the owners of
/// contexts nothing references any more (greenlets the thread's code dropped) are finalized
/// while their thread can still resume them (greenlet kills them with `GreenletExit`, and
/// their `finally` blocks run here), as CPython's reference counting does when the thread's
/// function returns. Finalizer errors are reported as unraisable. One pointer test when no
/// execution is suspended.
fn finalize_dropped_contexts(vm: &mut VmThread, state: NonNull<ThreadState>) {
    for _ in 0..THREAD_END_COLLECTIONS {
        // SAFETY: the ending thread's state stays registered and active until it retires.
        if unsafe { (*state.as_ptr()).exec_suspended }.is_null() {
            return;
        }
        if vm.rt.is_pending() {
            vm.rt
                .report_pending_unraisable(Value::NONE, "Exception ignored at thread exit");
        }
        vm.rt.collect();
        if vm.service_collector_queues().is_err() {
            vm.rt.clear_exception();
        }
    }
}

/// The calling OS thread's `_thread.get_ident()` (CPython's `PyThread_get_thread_ident`): its
/// `pthread_t` as an integer.
#[cfg(unix)]
pub fn current_ident() -> u64 {
    // SAFETY: pthread_self has no preconditions.
    raw_ident(unsafe { libc::pthread_self() })
}

/// The calling OS thread's `_thread.get_ident()` (CPython's `PyThread_get_thread_ident`): its
/// thread id, the same as its [`current_native_id`]. Never 0.
#[cfg(windows)]
pub fn current_ident() -> u64 {
    current_native_id()
}

/// `_thread.get_ident()` of the thread `handle` runs.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn spawned_ident(handle: &thread::JoinHandle<()>) -> u64 {
    raw_ident(handle.as_pthread_t())
}

/// `_thread.get_ident()` of the thread `handle` runs: its thread id.
#[cfg(windows)]
fn spawned_ident(handle: &thread::JoinHandle<()>) -> u64 {
    // SAFETY: the join handle owns the thread's handle, open with full access (`CreateThread`),
    // until it drops after this call.
    let id = unsafe { GetThreadId(handle.as_raw_handle()) };
    assert_ne!(
        id,
        0,
        "GetThreadId of an owned thread handle: {}",
        io::Error::last_os_error()
    );
    u64::from(id)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetThreadId(thread: RawHandle) -> u32;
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

/// `_thread.get_ident()` of an Emscripten pthread: its `pthread_t` as an integer.
#[cfg(target_os = "emscripten")]
fn raw_ident(thread: libc::pthread_t) -> u64 {
    u64::from(thread)
}

/// `threading.get_native_id()` of the calling thread: its Emscripten libc thread ID.
#[cfg(target_os = "emscripten")]
pub fn current_native_id() -> u64 {
    unsafe extern "C" {
        fn gettid() -> libc::pid_t;
    }
    // SAFETY: Emscripten's gettid reads the calling pthread's ID and has no preconditions.
    u64::from(unsafe { gettid() }.unsigned_abs())
}

/// `threading.get_native_id()` of the calling OS thread: its Mach thread id.
#[cfg(target_os = "macos")]
pub fn current_native_id() -> u64 {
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
pub fn current_native_id() -> u64 {
    // SAFETY: `gettid` has no arguments and cannot fail.
    let id = unsafe { libc::syscall(libc::SYS_gettid) };
    id.unsigned_abs()
}

/// `threading.get_native_id()` of the calling OS thread: its thread id, also its
/// `_thread.get_ident()` ([`current_ident`]), as in CPython. Never 0.
#[cfg(windows)]
pub fn current_native_id() -> u64 {
    // SAFETY: GetCurrentThreadId has no preconditions and cannot fail.
    u64::from(unsafe { GetCurrentThreadId() })
}

/// A thread for `stack` with no frame running. The bottom frame is a sentinel: four zero
/// header words (floats to the scanner) and no function, so its top is its base and the first
/// real frame goes right above it.
pub(crate) const fn fresh_thread(stack: &StackRegion) -> Thread {
    let mut th = Thread::new(stack.start(), stack.end());
    // SAFETY: the region holds far more than four slots.
    th.base = unsafe { stack.start().add(FRAME_HEADER_SLOTS) };
    th.high_water = th.base;
    th
}

/// The interpreter's thread registry: a doubly linked list, newest first, and the last holder.
/// Changed only under this interpreter's GIL.
pub struct Threads {
    /// The newest registered state, null when none.
    head: AtomicPtr<ThreadState>,
    /// The last active block; null between a thread's final release and
    /// the next take.
    active: AtomicPtr<ThreadState>,
    epoch: u64,
    /// The main thread's state.
    main: AtomicPtr<ThreadState>,
    /// The newest execution context orphaned with a suspended execution on its own value
    /// stack (ADR 0179), null when none: reported by every collection until freed.
    orphans: AtomicPtr<ExecContext>,
}

impl Threads {
    /// No thread states.
    pub const fn empty() -> Self {
        Self {
            head: AtomicPtr::new(null_mut()),
            active: AtomicPtr::new(null_mut()),
            epoch: 0,
            main: AtomicPtr::new(null_mut()),
            orphans: AtomicPtr::new(null_mut()),
        }
    }

    /// The head of the orphaned execution contexts' list.
    pub(crate) fn orphans(&self) -> *mut ExecContext {
        self.orphans.load(Ordering::Relaxed)
    }

    /// The head of the orphaned execution contexts' list, to link or unlink one.
    pub(crate) fn orphans_mut(&mut self) -> &mut *mut ExecContext {
        self.orphans.get_mut()
    }

    /// The main thread's state (null before the interpreter registered it).
    pub fn main(&self) -> *mut ThreadState {
        self.main.load(Ordering::SeqCst)
    }

    /// Records `state` as the main thread's.
    pub(crate) fn set_main(&self, state: *mut ThreadState) {
        self.main.store(state, Ordering::SeqCst);
    }

    /// Whether more than one state is registered.
    pub fn several(&self) -> bool {
        let head = self.head();
        // SAFETY: under the GIL, a non-null head stays registered during the read.
        !head.is_null() && !unsafe { (*head).next() }.is_null()
    }

    /// The newest registered state, null when none; follow `next` for the others.
    pub fn head(&self) -> *mut ThreadState {
        self.head.load(Ordering::SeqCst)
    }

    /// The last active block (null when none does).
    pub fn active(&self) -> *mut ThreadState {
        self.active.load(Ordering::SeqCst)
    }

    /// Records `state` as the last active block.
    pub(crate) fn set_active(&mut self, state: *mut ThreadState) {
        if self.active() != state {
            self.active.store(state, Ordering::SeqCst);
            self.epoch = self.epoch.wrapping_add(1);
        }
    }

    pub(crate) const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Starts a new epoch for work scoped to one execution of the GIL holder: the running
    /// thread switched execution contexts (ADR 0179), as a change of active block does.
    pub(crate) const fn advance_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Links `state` at the head: it is scanned by every collection from now on, and owned by
    /// the registry until [`Self::unregister`] or the interpreter's end.
    pub fn register(&mut self, state: Box<ThreadState>) -> NonNull<ThreadState> {
        // The registry owns the allocation until `unregister` or `drop` turns it back into the
        // box.
        let state = NonNull::from(Box::leak(state));
        let head = self.head();
        // SAFETY: nothing else refers to the state yet; the old head, if any, is a registered
        // state.
        unsafe {
            (*state.as_ptr()).next.store(head, Ordering::Release);
            (*state.as_ptr()).prev = null_mut();
            if !head.is_null() {
                (*head).prev = state.as_ptr();
            }
        }
        self.head.store(state.as_ptr(), Ordering::SeqCst);
        state
    }

    /// Unlinks `state` and hands its box back.
    ///
    /// # Safety
    /// `state` is registered here and is not the active state.
    pub unsafe fn unregister(&mut self, state: NonNull<ThreadState>) -> Box<ThreadState> {
        debug_assert!(
            state.as_ptr() != self.active(),
            "unregistering the active thread"
        );
        // SAFETY: `state` and its neighbours are registered states (caller contract).
        unsafe {
            let (prev, next) = ((*state.as_ptr()).prev, (*state.as_ptr()).next());
            if prev.is_null() {
                self.head.store(next, Ordering::SeqCst);
            } else {
                (*prev).next.store(next, Ordering::SeqCst);
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            // Once returned to its owner the block is movable: no timer may keep its address.
            drop((*state.as_ptr()).cpu_sampler.take());
            drop((*state.as_ptr()).stack_sampler.take());
            (*state.as_ptr()).orphan_contexts(Some(self.orphans.get_mut()));
            ThreadReaders::synchronize();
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
        let mut state = self.head();
        let active = self.active();
        self.head.store(null_mut(), Ordering::SeqCst);
        self.main.store(null_mut(), Ordering::SeqCst);
        self.active.store(null_mut(), Ordering::SeqCst);
        ThreadReaders::synchronize();
        while !state.is_null() {
            // SAFETY: registered states came from `Box::into_raw`; each is freed once, here,
            // or left to its thread.
            unsafe {
                let next = (*state).next();
                if state == active || (*state).kind == ThreadKind::Main || (*state).ident() == 0 {
                    (*state).orphan_contexts(None);
                    drop(Box::from_raw(state));
                }
                state = next;
            }
        }
    }
}
