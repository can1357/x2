//! The global interpreter lock (docs/design/threads.md §4) and the waiting primitive of x2's own
//! blocking calls (§5.2).
//!
//! One thread runs Python at a time: the one holding the GIL. A thread releases it around every
//! blocking call ([`crate::state::VmThread::allow_threads`]) and hands it over at a safepoint
//! when another thread has waited one switch interval for it (`Thread::POLL_GIL`). The
//! algorithm is CPython's (`Python/ceval_gil.c`): a mutex and a condition variable, a drop
//! request after `sys.getswitchinterval()` without a switch, and forced switching, so a thread
//! that drops the GIL on request does not take it straight back.
//!
//! [`WaitWord`] is a futex-style word (Linux `futex`, macOS `__ulock_wait`): every lock, join,
//! queue and sleep wait of the runtime is a wait on the waiting thread's own word with the GIL
//! released, and the signal handler wakes the main thread's word ([`wake_main`]) so its wait
//! returns and it runs the Python signal handlers, as CPython interrupts main-thread waits.

use core::cell::Cell;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use abi::Thread;

use crate::threads::ThreadState;

/// CPython's default switch interval (`sys.getswitchinterval()`), in microseconds.
pub const DEFAULT_INTERVAL_US: u64 = 5_000;

/// Bumped whenever a machine-code write window closes ([`note_code_write`]).
static CODE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// The wait word of the main thread of the newest interpreter: the signal handler wakes it.
static MAIN_WAIT: AtomicPtr<AtomicU32> = AtomicPtr::new(null_mut());

/// A signal arrived while a thread other than the main one held the GIL: that thread cleared
/// `POLL_SIGNAL`, and the main thread raises it again when it next runs (docs/design/threads.md
/// §9).
static SIGNAL_DEFERRED: AtomicBool = AtomicBool::new(false);

/// Records a signal that only the main thread may handle.
pub(crate) fn defer_signal() {
    SIGNAL_DEFERRED.store(true, Ordering::Release);
}

/// Takes the deferred signal, if any.
pub(crate) fn take_deferred_signal() -> bool {
    SIGNAL_DEFERRED.swap(false, Ordering::AcqRel)
}

/// Whether a deferred signal waits for the main thread.
pub(crate) fn signal_deferred() -> bool {
    SIGNAL_DEFERRED.load(Ordering::Acquire)
}

thread_local! {
    /// The thread state this OS thread runs (null when it runs none).
    static CURRENT: Cell<*mut ThreadState> = const { Cell::new(null_mut()) };
    /// Whether this OS thread holds a GIL.
    static HOLDS: Cell<bool> = const { Cell::new(false) };
    /// The code epoch this OS thread last synchronised its instruction stream to.
    #[cfg(target_arch = "x86_64")]
    static SEEN_EPOCH: Cell<u64> = const { Cell::new(0) };
}

/// The thread state the calling OS thread runs, or null.
pub fn current_thread_state() -> *mut ThreadState {
    CURRENT.with(Cell::get)
}

/// Records the thread state the calling OS thread runs (null when it stops running one).
pub fn set_current_thread_state(state: *mut ThreadState) {
    CURRENT.with(|current| current.set(state));
}

/// Whether the calling OS thread holds a GIL.
pub fn holds_gil() -> bool {
    HOLDS.with(Cell::get)
}

/// Records whether the calling OS thread holds a GIL outside [`Gil::take`]/[`Gil::release`]:
/// an interpreter's creator holds its GIL from the start until the interpreter drops.
pub(crate) fn set_holds_gil(holds: bool) {
    HOLDS.with(|cell| cell.set(holds));
}

/// A machine-code write window closed: threads taking the GIL from now on synchronise their
/// instruction streams first (docs/design/threads.md §7.6).
pub fn note_code_write() {
    CODE_EPOCH.fetch_add(1, Ordering::Release);
}

/// Makes `word` the main thread's wait word, the one [`wake_main`] wakes, unless another
/// interpreter's word is set.
pub(crate) fn set_main_wait(word: &WaitWord) {
    // Signals belong to the main thread of the process's first interpreter: a later
    // interpreter (a subinterpreter) leaves its word unclaimed.
    let _ = MAIN_WAIT.compare_exchange(
        null_mut(),
        word.0.as_ptr().cast(),
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

/// Makes `word` the main thread's wait word unconditionally: the child of a fork, whose
/// forking thread became the main thread.
pub(crate) fn reset_main_wait(word: &WaitWord) {
    MAIN_WAIT.store(word.0.as_ptr().cast(), Ordering::Release);
}

/// Forgets `word` as the main thread's wait word if it is the current one (its interpreter
/// ends).
pub(crate) fn clear_main_wait(word: &WaitWord) {
    let _ = MAIN_WAIT.compare_exchange(
        word.0.as_ptr().cast(),
        null_mut(),
        Ordering::AcqRel,
        Ordering::Relaxed,
    );
}

/// Wakes the main thread if it waits in one of the runtime's blocking calls: the signal
/// handler calls it after tripping a signal. Async-signal-safe: one atomic load and one
/// system call.
pub fn wake_main() {
    let word = MAIN_WAIT.load(Ordering::Acquire);
    if !word.is_null() {
        // SAFETY: the word belongs to a thread state that stays allocated while registered
        // here; a stale address only costs a spurious wake of whatever waits there.
        unsafe { wake(&*word, true) };
    }
}

/// How a [`WaitWord::wait`] ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wait {
    /// It returned: the word changed, a waker called, or spuriously; the caller re-checks.
    Woken,
    /// The deadline passed.
    TimedOut,
    /// A signal handler ran on this thread (or woke it): the main thread runs the Python
    /// handlers before waiting again.
    Interrupted,
}

/// A 32-bit word threads wait on until another thread changes it and wakes them.
#[derive(Debug, Default)]
pub struct WaitWord(AtomicU32);

impl WaitWord {
    /// A word holding 0.
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// The word's value.
    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    /// Stores `value`.
    pub fn set(&self, value: u32) {
        self.0.store(value, Ordering::Release);
    }

    /// The word itself, for waits that test other conditions too.
    pub const fn atomic(&self) -> &AtomicU32 {
        &self.0
    }

    /// Sleeps while the word holds `expected`, at most until `deadline` (`None`: no limit).
    /// Returns after a wake, a changed word, a timeout or a signal handler, or spuriously.
    pub fn wait(&self, expected: u32, deadline: Option<Instant>) -> Wait {
        let timeout = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Wait::TimedOut;
                }
                Some(remaining)
            }
            None => None,
        };
        match platform_wait(&self.0, expected, timeout) {
            Waited::Interrupted => Wait::Interrupted,
            Waited::TimedOut if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                Wait::TimedOut
            }
            Waited::TimedOut | Waited::Returned => Wait::Woken,
        }
    }

    /// Wakes one thread waiting on the word. Async-signal-safe.
    pub fn wake_one(&self) {
        wake(&self.0, false);
    }

    /// Wakes every thread waiting on the word. Async-signal-safe.
    pub fn wake_all(&self) {
        wake(&self.0, true);
    }
}

/// What the platform wait reported.
enum Waited {
    /// Woken, the word differed, or an error that the caller treats as spurious.
    Returned,
    /// The timeout elapsed.
    TimedOut,
    /// A signal handler ran on the waiting thread.
    Interrupted,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn __ulock_wait(
        operation: u32,
        address: *mut core::ffi::c_void,
        value: u64,
        timeout_us: u32,
    ) -> core::ffi::c_int;
    fn __ulock_wake(
        operation: u32,
        address: *mut core::ffi::c_void,
        wake_value: u64,
    ) -> core::ffi::c_int;
}

/// `UL_COMPARE_AND_WAIT`: wait while a 32-bit word holds the value.
#[cfg(target_os = "macos")]
const UL_COMPARE_AND_WAIT: u32 = 1;
/// `ULF_WAKE_ALL`: wake every waiter.
#[cfg(target_os = "macos")]
const ULF_WAKE_ALL: u32 = 0x100;
/// `ULF_NO_ERRNO`: return `-errno` instead of setting `errno`.
#[cfg(target_os = "macos")]
const ULF_NO_ERRNO: u32 = 0x0100_0000;

#[cfg(target_os = "macos")]
fn platform_wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) -> Waited {
    // 0 means no timeout; longer waits are cut at about 71 minutes and resumed by the caller.
    let micros = timeout.map_or(0, |timeout| {
        u32::try_from(timeout.as_micros().max(1)).unwrap_or(u32::MAX)
    });
    // SAFETY: the word is a live, aligned 32-bit atomic for the duration of the call.
    let result = unsafe {
        __ulock_wait(
            UL_COMPARE_AND_WAIT | ULF_NO_ERRNO,
            word.as_ptr().cast(),
            u64::from(expected),
            micros,
        )
    };
    match -result {
        libc::ETIMEDOUT => Waited::TimedOut,
        libc::EINTR => Waited::Interrupted,
        _ => Waited::Returned,
    }
}

#[cfg(target_os = "macos")]
fn wake(word: &AtomicU32, all: bool) {
    let flags = if all { ULF_WAKE_ALL } else { 0 };
    // SAFETY: the word is a live, aligned 32-bit atomic; waking an address nobody waits on
    // only returns an error.
    unsafe {
        __ulock_wake(
            UL_COMPARE_AND_WAIT | ULF_NO_ERRNO | flags,
            word.as_ptr().cast(),
            0,
        );
    }
}

#[cfg(target_os = "linux")]
fn platform_wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) -> Waited {
    let spec = timeout.map(|timeout| libc::timespec {
        tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(libc::time_t::MAX),
        tv_nsec: libc::c_long::from(timeout.subsec_nanos() as i32),
    });
    let spec_ptr = spec
        .as_ref()
        .map_or(core::ptr::null(), |spec| core::ptr::from_ref(spec));
    // SAFETY: the word is a live, aligned 32-bit atomic and `spec_ptr` is null or points at a
    // timespec that outlives the call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
            expected,
            spec_ptr,
        )
    };
    if result == 0 {
        return Waited::Returned;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ETIMEDOUT) => Waited::TimedOut,
        Some(libc::EINTR) => Waited::Interrupted,
        _ => Waited::Returned,
    }
}

#[cfg(target_os = "linux")]
fn wake(word: &AtomicU32, all: bool) {
    let count = if all { i32::MAX } else { 1 };
    // SAFETY: the word is a live, aligned 32-bit atomic; waking an address nobody waits on
    // does nothing.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
            count,
        );
    }
}

/// The lock's state, behind its mutex.
#[derive(Debug)]
struct GilState {
    /// Some thread holds the GIL.
    locked: bool,
    /// The thread state that took it last (its address).
    holder: usize,
    /// Hand-overs to a different thread so far.
    switches: u64,
    /// Threads waiting to take it.
    waiting: u32,
    /// Interpreter shutdown began: threads other than the main one never take it again.
    finalizing: bool,
    /// The main thread's state (its address).
    main: usize,
}

/// One interpreter's GIL; see the module docs.
#[derive(Debug)]
pub struct Gil {
    /// The lock's state.
    state: Mutex<GilState>,
    /// Signalled when the GIL is released.
    released: Condvar,
    /// Signalled when a thread took the GIL: forced switching waits for it.
    switched: Condvar,
    /// `sys.getswitchinterval()` in microseconds.
    interval_us: AtomicU64,
    /// The interpreter's poll word, where a waiting thread asks the holder to drop the GIL.
    eval_breaker: AtomicPtr<AtomicU32>,
}

impl Gil {
    /// A GIL held by `main`, the interpreter's first thread, with CPython's default switch
    /// interval and no poll word yet ([`Self::set_eval_breaker`]).
    pub fn new(main: *const ThreadState) -> Self {
        Self {
            state: Mutex::new(GilState {
                locked: true,
                holder: main.addr(),
                switches: 0,
                waiting: 0,
                finalizing: false,
                main: main.addr(),
            }),
            released: Condvar::new(),
            switched: Condvar::new(),
            interval_us: AtomicU64::new(DEFAULT_INTERVAL_US),
            eval_breaker: AtomicPtr::new(null_mut()),
        }
    }

    /// Records the interpreter's poll word (its address never changes).
    pub fn set_eval_breaker(&self, poll: &AtomicU32) {
        self.eval_breaker
            .store(core::ptr::from_ref(poll).cast_mut(), Ordering::Release);
    }

    /// `sys.getswitchinterval()` in microseconds.
    pub fn interval_us(&self) -> u64 {
        self.interval_us.load(Ordering::Relaxed)
    }

    /// `sys.setswitchinterval()`: the interval in microseconds (at least 1).
    pub fn set_interval_us(&self, micros: u64) {
        self.interval_us.store(micros.max(1), Ordering::Relaxed);
    }

    /// The lock's state, also after a thread panicked while holding the mutex.
    fn lock(&self) -> MutexGuard<'_, GilState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether some thread waits to take the GIL.
    pub fn has_waiters(&self) -> bool {
        self.lock().waiting > 0
    }

    /// Takes the GIL for `state`, waiting while another thread holds it; after each switch
    /// interval without a hand-over it asks the holder to drop it. Once the interpreter
    /// finalizes, a thread other than the main one never returns from here (it hangs, as
    /// CPython's daemon threads do, gh-87135). The caller then installs `state` in the active
    /// slot (`VmThread::switch_thread`).
    pub fn take(&self, state: *const ThreadState) {
        let me = state.addr();
        let mut guard = self.lock();
        if guard.finalizing && me != guard.main {
            drop(guard);
            hang();
        }
        if guard.locked {
            guard.waiting += 1;
            loop {
                let switches = guard.switches;
                let interval = Duration::from_micros(self.interval_us());
                let (next, timeout) = self
                    .released
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next;
                if guard.finalizing && me != guard.main {
                    guard.waiting -= 1;
                    // A forced release may be waiting for this thread to take over.
                    self.switched.notify_all();
                    drop(guard);
                    hang();
                }
                if !guard.locked {
                    break;
                }
                if timeout.timed_out() && guard.switches == switches {
                    self.request_drop();
                }
            }
            guard.waiting -= 1;
        }
        guard.locked = true;
        if guard.holder != me {
            guard.holder = me;
            guard.switches += 1;
        }
        self.switched.notify_all();
        drop(guard);
        synchronize_instructions();
        HOLDS.with(|holds| holds.set(true));
    }

    /// Releases the GIL that `state` holds. With `forced` and a thread waiting, returns only
    /// once another thread took it (CPython's forced switching).
    pub fn release(&self, state: *const ThreadState, forced: bool) {
        HOLDS.with(|holds| holds.set(false));
        let me = state.addr();
        let mut guard = self.lock();
        guard.locked = false;
        self.released.notify_one();
        if forced {
            while guard.waiting > 0 && guard.holder == me && !guard.locked {
                guard = self
                    .switched
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Asks the holder to drop the GIL at its next safepoint.
    fn request_drop(&self) {
        let poll = self.eval_breaker.load(Ordering::Acquire);
        if !poll.is_null() {
            // SAFETY: the poll word lives in the interpreter, which outlives every thread
            // that can still take its GIL (threads hang once it finalizes).
            unsafe { (*poll).fetch_or(Thread::POLL_GIL, Ordering::Relaxed) };
        }
    }

    /// Interpreter shutdown: from now on, threads other than the main one that try to take
    /// the GIL hang; threads waiting for it now hang when they wake.
    pub fn set_finalizing(&self) {
        let mut guard = self.lock();
        guard.finalizing = true;
        self.released.notify_all();
    }

    /// Whether the interpreter finalizes ([`Self::set_finalizing`]).
    pub fn finalizing(&self) -> bool {
        self.lock().finalizing
    }

    /// The interpreter is being freed: threads waiting for the GIL hang from now on, and the
    /// poll word is forgotten, so no waiter writes into freed memory.
    pub fn retire(&self) {
        let mut guard = self.lock();
        guard.finalizing = true;
        self.eval_breaker.store(null_mut(), Ordering::Release);
        self.released.notify_all();
    }
}

/// Never returns: a thread that may no longer run Python waits forever, touching nothing of
/// the interpreter.
fn hang() -> ! {
    loop {
        thread::park();
    }
}

/// Makes the calling OS thread see machine code that other threads wrote while it was parked:
/// `isb` on aarch64 (the invalidation itself was broadcast by the writer), and on x86-64 a
/// serialising `cpuid` when code was written since this thread last synchronised
/// (docs/design/threads.md §7.6).
#[inline]
fn synchronize_instructions() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `isb` discards prefetched instructions; it reads and writes no memory, register
    // or flag.
    unsafe {
        core::arch::asm!("isb", options(nostack, preserves_flags));
    }
    #[cfg(target_arch = "x86_64")]
    {
        let epoch = CODE_EPOCH.load(Ordering::Acquire);
        if SEEN_EPOCH.with(Cell::get) != epoch {
            let _ = core::arch::x86_64::__cpuid(0);
            SEEN_EPOCH.with(|seen| seen.set(epoch));
        }
    }
}
