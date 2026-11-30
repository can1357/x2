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
//! [`WaitWord`] is a futex-style word (Linux `futex`, macOS `__ulock_wait`, Windows
//! `WaitOnAddress`): every lock, join, queue and sleep wait of the runtime is a wait on the
//! waiting thread's own word with the GIL released, and the signal handler wakes the main
//! thread's word ([`wake_main`]) so its wait returns and it runs the Python signal handlers, as
//! CPython interrupts main-thread waits. Windows runs signal handlers on a thread of their own,
//! so no wait there ends as [`Wait::Interrupted`] by itself: the handler's wake changes the word,
//! the wait returns [`Wait::Woken`], and the waiter's own signal check takes over.
//! Browser builds run on a single thread: a wait word can be checked, but it cannot be
//! used to block for another thread.

use core::cell::Cell;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
#[cfg(not(target_os = "emscripten"))]
use std::thread;
#[cfg(not(target_os = "emscripten"))]
use std::time::Duration;
use std::time::Instant;

#[cfg(not(target_os = "emscripten"))]
use abi::Thread;

use crate::threads::ThreadState;

/// CPython's default switch interval (`sys.getswitchinterval()`), in microseconds.
pub const DEFAULT_INTERVAL_US: u64 = 5_000;

/// Bumped whenever a machine-code write window closes ([`note_code_write`]).
static CODE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// A signal increments the wait word without changing the unpark bit.
const SIGNAL_WAKE: u32 = 2;

/// The bit an unpark sets in a parked thread's wait word.
pub(crate) const UNPARKED: u32 = 1;

thread_local! {
    /// The thread state this OS thread runs (null when it runs none).
    static CURRENT: Cell<*mut ThreadState> = const { Cell::new(null_mut()) };
    /// Whether this OS thread holds a GIL.
    static HOLDS: Cell<bool> = const { Cell::new(false) };
    /// The code epoch this OS thread last synchronised its instruction stream to.
    #[cfg(target_arch = "x86_64")]
    static SEEN_EPOCH: Cell<u64> = const { Cell::new(0) };
    /// When this OS thread last released a GIL ([`Gil::release`]); `None` before its first
    /// release.
    #[cfg(not(target_os = "emscripten"))]
    static RELEASED_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// How long a thread must have been away from the GIL since its last voluntary release (in the
/// system call it released around, then waiting to take the GIL back) before losing a race for
/// it makes the next release hand the GIL to it (ADR 0211): longer than a system call that
/// does not block takes, and shorter than a wait for another thread or process to answer.
/// Measured when the race is lost, not when the take starts: a thread whose call returned at
/// once (a read that found data) and that then waits while another thread keeps winning the
/// races (one looping on readiness polls that find the same unread data) gets the GIL after
/// this long, instead of after a switch interval; and a thread just handed the GIL that loops
/// on such calls cannot keep it from the thread doing the work. A thread preempted by a forced
/// release is never handed the GIL.
#[cfg(not(target_os = "emscripten"))]
const SLEEPER: Duration = Duration::from_micros(30);

/// The thread state the calling OS thread runs, or null.
#[inline]
pub fn current_thread_state() -> *mut ThreadState {
    CURRENT.with(Cell::get)
}

/// Records the thread state the calling OS thread runs (null when it stops running one).
pub fn set_current_thread_state(state: *mut ThreadState) {
    CURRENT.with(|current| current.set(state));
}

/// Whether the calling OS thread holds a GIL.
#[inline]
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

/// Notifies the targeted block of a signal before waking its waiter.
pub(crate) fn wake_signal(word: &WaitWord) {
    word.0.fetch_add(SIGNAL_WAKE, Ordering::Release);
    wake(&word.0, true);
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
    /// Blocking this wait would require a second thread, which this browser VM does not have.
    #[cfg(target_os = "emscripten")]
    Unavailable,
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
    #[inline]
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
    /// In the single-threaded browser, returns immediately if it would have to block.
    pub fn wait(&self, expected: u32, deadline: Option<Instant>) -> Wait {
        let timeout = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if timeout.is_some_and(|remaining| remaining.is_zero()) {
            return Wait::TimedOut;
        }
        if self.get() != expected {
            return Wait::Woken;
        }
        #[cfg(target_os = "emscripten")]
        return Wait::Unavailable;
        #[cfg(not(target_os = "emscripten"))]
        match platform_wait(&self.0, expected, timeout) {
            Waited::Interrupted => Wait::Interrupted,
            Waited::TimedOut if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                Wait::TimedOut
            }
            Waited::TimedOut | Waited::Returned => Wait::Woken,
        }
    }

    /// Wakes one thread waiting on the word. Async-signal-safe (on Windows, where signal
    /// handlers run as ordinary threads, callable from any thread).
    pub fn wake_one(&self) {
        wake(&self.0, false);
    }

    /// Wakes every thread waiting on the word. Async-signal-safe (on Windows, where signal
    /// handlers run as ordinary threads, callable from any thread).
    pub fn wake_all(&self) {
        wake(&self.0, true);
    }
}

/// What the platform wait reported.
#[cfg(not(target_os = "emscripten"))]
enum Waited {
    /// Woken, the word differed, or an error that the caller treats as spurious.
    Returned,
    /// The timeout elapsed.
    TimedOut,
    /// A signal handler ran on the waiting thread.
    #[cfg_attr(
        windows,
        expect(
            dead_code,
            reason = "Windows signal handlers run on their own thread and interrupt no wait"
        )
    )]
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
    let spec_ptr = spec.as_ref().map_or(core::ptr::null(), core::ptr::from_ref);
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

#[cfg(windows)]
#[link(name = "synchronization")]
unsafe extern "system" {
    fn WaitOnAddress(
        address: *const core::ffi::c_void,
        compare: *const core::ffi::c_void,
        size: usize,
        milliseconds: u32,
    ) -> i32;
    fn WakeByAddressSingle(address: *const core::ffi::c_void);
    fn WakeByAddressAll(address: *const core::ffi::c_void);
}

/// `INFINITE`: a wait without a timeout.
#[cfg(windows)]
const INFINITE: u32 = u32::MAX;
/// `ERROR_TIMEOUT`: what `GetLastError` reports after a wait timed out.
#[cfg(windows)]
const ERROR_TIMEOUT: i32 = 1460;

#[cfg(windows)]
fn platform_wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) -> Waited {
    // Rounded up, so a wait shorter than a millisecond sleeps instead of spinning; waits past
    // about 49 days are cut short and resumed by the caller.
    let milliseconds = timeout.map_or(INFINITE, |timeout| {
        u32::try_from(timeout.as_nanos().div_ceil(1_000_000))
            .unwrap_or(u32::MAX)
            .min(INFINITE - 1)
    });
    // SAFETY: the word is a live, aligned 32-bit atomic for the duration of the call, and
    // `expected` is the 32-bit value it is compared with.
    let woken = unsafe {
        WaitOnAddress(
            word.as_ptr().cast_const().cast(),
            (&raw const expected).cast(),
            size_of::<u32>(),
            milliseconds,
        )
    };
    if woken != 0 {
        return Waited::Returned;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(ERROR_TIMEOUT) => Waited::TimedOut,
        _ => Waited::Returned,
    }
}

#[cfg(windows)]
fn wake(word: &AtomicU32, all: bool) {
    let address = word.as_ptr().cast_const().cast();
    // SAFETY: the word is a live, aligned 32-bit atomic; waking an address nobody waits on
    // does nothing.
    unsafe {
        if all {
            WakeByAddressAll(address);
        } else {
            WakeByAddressSingle(address);
        }
    }
}

#[cfg(target_os = "emscripten")]
fn wake(_: &AtomicU32, _: bool) {
    // No other thread can be waiting. The caller already updated the word.
}

/// The lock's state, behind its mutex.
#[derive(Debug)]
struct GilState {
    /// Some thread holds the GIL.
    locked: bool,
    /// The thread state that took it last (its address).
    holder: usize,
    /// Binding token of the current/last holder (0 for unjoined GILs).
    holder_token: usize,
    /// Hand-overs to a different thread so far.
    switches: u64,
    /// Threads waiting to take it.
    waiting: u32,
    /// Previous holders waiting for a forced handover to finish.
    switching: u32,
    /// Interpreter shutdown began: threads other than the main one never take it again.
    finalizing: bool,
    /// The main thread's state (its address).
    main: usize,
    /// Binding token pinning this lock (`pin_count > 0`): only takes with this token may
    /// acquire while pinned (ADR 0205).
    pinned_token: usize,
    /// Active pins held by threads of `pinned_token` detached inside per-binding image code.
    pin_count: u32,
    /// A waiter from another binding waited past a switch interval and requested a handover
    /// (ADR 0205); cleared when another binding acquires or no waiters remain.
    handover_requested: bool,
    /// Releases so far, hand-overs included: a waiter that saw one happen and still finds the
    /// GIL taken lost the race for it to a thread that took it straight back.
    releases: u64,
    /// The waiter that lost such a race (its thread state's address), 0 when none did: the next
    /// release hands the GIL to it directly instead of freeing it (ADR 0211).
    starving: usize,
}

/// The lock an interpreter's GIL is joined to ([`Gil::join`]): the C API lock of ADR 0113.
#[derive(Debug)]
struct Joined {
    /// The lock taken after the GIL and released before it.
    lock: Arc<Gil>,
    /// What [`Self::on_take`] receives: the joining interpreter's identity.
    token: usize,
    /// Runs on the taking thread each time it took `lock`, before the take returns.
    on_take: unsafe fn(usize),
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
    /// Where [`GilState::starving`] waits: signalled when a release hands it the GIL.
    handed: Condvar,
    /// `sys.getswitchinterval()` in microseconds.
    interval_us: AtomicU64,
    /// The interpreter's poll word, where a waiting thread asks the holder to drop the GIL.
    eval_breaker: AtomicPtr<AtomicU32>,
    /// The lock this GIL is joined to ([`Self::join`]), or null.
    joined: AtomicPtr<Joined>,
    /// Lock-free mirror of [`GilState::handover_requested`] so uncontended pinned detaches
    /// check handover requests without locking the mutex (ADR 0205).
    handover_pending: AtomicBool,
}

impl Gil {
    /// A GIL held by `main`, the interpreter's first thread, with CPython's default switch
    /// interval and no poll word yet ([`Self::set_eval_breaker`]).
    pub fn new(main: *const ThreadState) -> Self {
        Self {
            state: Mutex::new(GilState {
                locked: true,
                holder: main.addr(),
                holder_token: 0,
                switches: 0,
                waiting: 0,
                switching: 0,
                finalizing: false,
                main: main.addr(),
                pinned_token: 0,
                pin_count: 0,
                handover_requested: false,
                releases: 0,
                starving: 0,
            }),
            released: Condvar::new(),
            switched: Condvar::new(),
            handed: Condvar::new(),
            interval_us: AtomicU64::new(DEFAULT_INTERVAL_US),
            eval_breaker: AtomicPtr::new(null_mut()),
            joined: AtomicPtr::new(null_mut()),
            handover_pending: AtomicBool::new(false),
        }
    }

    /// A lock nobody holds, for joining interpreters' GILs to ([`Self::join`]); it never
    /// finalizes and its poll word is the holder's, set at each take through a join.
    pub const fn unlocked() -> Self {
        Self {
            state: Mutex::new(GilState {
                locked: false,
                holder: 0,
                holder_token: 0,
                switches: 0,
                waiting: 0,
                switching: 0,
                finalizing: false,
                main: 0,
                pinned_token: 0,
                pin_count: 0,
                handover_requested: false,
                releases: 0,
                starving: 0,
            }),
            released: Condvar::new(),
            switched: Condvar::new(),
            handed: Condvar::new(),
            interval_us: AtomicU64::new(DEFAULT_INTERVAL_US),
            eval_breaker: AtomicPtr::new(null_mut()),
            joined: AtomicPtr::new(null_mut()),
            handover_pending: AtomicBool::new(false),
        }
    }

    /// Joins this GIL to `lock` (ADR 0113): from now on every take of this GIL also takes
    /// `lock` and then runs `on_take(token)` on the taking thread, and every release releases
    /// `lock` first. Replaces an earlier join.
    ///
    /// The caller holds this GIL and has taken `lock` itself (with the same thread state).
    pub fn join(&self, lock: Arc<Self>, token: usize, on_take: unsafe fn(usize)) {
        lock.eval_breaker
            .store(self.eval_breaker.load(Ordering::Acquire), Ordering::Release);
        let joined = Box::into_raw(Box::new(Joined {
            lock,
            token,
            on_take,
        }));
        let previous = self.joined.swap(joined, Ordering::AcqRel);
        if !previous.is_null() {
            // SAFETY: made by `Box::into_raw` above in an earlier join; only the holder of this
            // GIL reads it, and that is the caller.
            drop(unsafe { Box::from_raw(previous) });
        }
    }

    /// Joins this GIL, which the calling thread does not hold, to `lock`, which it holds
    /// (ADR 0113: the interpreter bound first joins when a second one binds). Waits for this
    /// GIL as `state` (any address no thread of this interpreter takes it with), joins it
    /// ([`Self::join`]) and releases it, which releases `lock` too; returns true. Returns
    /// false, with nothing changed and `lock` still held, when the interpreter finalizes
    /// (where [`Self::take`] would hang). A GIL the calling thread holds besides stays held.
    ///
    /// No thread holding this GIL may wait for anything the caller holds; the joined lock
    /// is one of those only after the join.
    pub fn join_from(
        &self,
        lock: Arc<Self>,
        token: usize,
        on_take: unsafe fn(usize),
        state: *const ThreadState,
    ) -> bool {
        if !self.acquire(state) {
            return false;
        }
        let holds = HOLDS.with(Cell::get);
        self.join(lock, token, on_take);
        self.release(state, false);
        HOLDS.with(|cell| cell.set(holds));
        true
    }

    /// Ends the join ([`Self::join`]) and returns the lock, which the caller still holds and
    /// releases itself; `None` when this GIL was not joined.
    ///
    /// The caller holds this GIL.
    pub fn leave(&self) -> Option<Arc<Self>> {
        let joined = self.joined.swap(null_mut(), Ordering::AcqRel);
        if joined.is_null() {
            return None;
        }
        // SAFETY: made by `Box::into_raw` in `join`; only the holder of this GIL (the caller)
        // reads it, and it is no longer reachable.
        let joined = unsafe { Box::from_raw(joined) };
        Some(joined.lock)
    }

    /// The joined lock's take ([`Self::join`]) after this GIL was taken for `state`.
    fn take_joined(&self, state: *const ThreadState) {
        let joined = self.joined.load(Ordering::Acquire);
        if joined.is_null() {
            return;
        }
        // SAFETY: a join lives until `leave` or the next `join`, which only the holder of this
        // GIL runs: this thread, which holds it now.
        let joined = unsafe { &*joined };
        joined.lock.take_for(state, joined.token);
        joined
            .lock
            .eval_breaker
            .store(self.eval_breaker.load(Ordering::Acquire), Ordering::Release);
        #[cfg(not(target_os = "emscripten"))]
        if joined.lock.handover_pending.load(Ordering::Acquire) {
            let guard = joined.lock.lock();
            if guard.handover_requested && guard.pin_count == 0 {
                joined.lock.request_drop();
            }
        }
        // SAFETY: the joiner's hook, run by the thread that now holds both locks.
        unsafe { (joined.on_take)(joined.token) };
    }

    /// Whether another binding has requested a handover on the joined C API lock and no pin
    /// currently prevents yielding (ADR 0205). Fast single atomic load when uncontended.
    ///
    /// The caller holds this GIL (and therefore the joined lock if joined).
    pub fn joined_handover_requested(&self) -> bool {
        let joined = self.joined.load(Ordering::Acquire);
        if joined.is_null() {
            return false;
        }
        // SAFETY: caller holds this GIL, so the join stays live.
        let lock = unsafe { &(*joined).lock };
        if !lock.handover_pending.load(Ordering::Acquire) {
            return false;
        }
        let guard = lock.lock();
        guard.handover_requested && guard.pin_count == 0 && guard.waiting > 0
    }

    /// Pins the joined C API lock to this GIL's binding token before releasing the GIL
    /// (ADR 0205): while pinned, only threads of the same binding may take the joined lock.
    /// Returns true if a joined lock was pinned.
    ///
    /// The caller holds this GIL (and therefore the joined lock if joined).
    pub fn pin_joined(&self) -> bool {
        let joined = self.joined.load(Ordering::Acquire);
        if joined.is_null() {
            return false;
        }
        // SAFETY: caller holds this GIL, so the join stays live.
        let joined = unsafe { &*joined };
        joined.lock.pin(joined.token);
        true
    }

    /// Undoes one [`Self::pin_joined`] after taking this GIL back.
    ///
    /// The caller holds this GIL (and therefore the joined lock if joined).
    pub fn unpin_joined(&self) {
        let joined = self.joined.load(Ordering::Acquire);
        if joined.is_null() {
            return;
        }
        // SAFETY: caller holds this GIL, so the join stays live.
        let joined = unsafe { &*joined };
        joined.lock.unpin(joined.token);
    }

    /// Pins this lock to `token`; caller holds the lock.
    fn pin(&self, token: usize) {
        let mut guard = self.lock();
        debug_assert!(guard.locked);
        if guard.pin_count == 0 {
            guard.pinned_token = token;
        } else {
            debug_assert_eq!(guard.pinned_token, token);
        }
        guard.pin_count += 1;
    }

    /// Undoes one [`Self::pin`] for `token`; caller holds the lock. If a handover request
    /// arrived while pinned and no pins remain, re-arms the holder's eval breaker.
    fn unpin(&self, token: usize) {
        let mut guard = self.lock();
        debug_assert!(guard.locked);
        debug_assert!(guard.pin_count > 0 && guard.pinned_token == token);
        guard.pin_count -= 1;
        if guard.pin_count == 0 {
            guard.pinned_token = 0;
            #[cfg(not(target_os = "emscripten"))]
            if guard.handover_requested {
                self.request_drop();
            }
        }
    }

    /// Publishes the actual GIL holder's poll word for blocked waiters.
    pub fn set_eval_breaker(&self, poll: &AtomicU32) {
        let poll = core::ptr::from_ref(poll).cast_mut();
        self.eval_breaker.store(poll, Ordering::Release);
        let joined = self.joined.load(Ordering::Acquire);
        if !joined.is_null() {
            // SAFETY: the holder of this GIL is the only one who can replace this join.
            let lock = unsafe { &(*joined).lock };
            lock.eval_breaker.store(poll, Ordering::Release);
        }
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

    /// Takes the GIL for a reader that runs no Python and installs no thread state (the
    /// remote-debugging inspector, ADR 0122), runs `inspect` while holding it and releases it.
    /// A holder is asked at once to drop the GIL at its next safe point. `inspect` receives
    /// the address of the thread state that held the GIL when the call began, 0 when nobody
    /// did. `None`, without running `inspect`, once the interpreter finalizes or when the
    /// single-threaded browser cannot wait for the GIL. The joined lock (ADR 0113) is not
    /// taken: the inspector touches no C API state.
    pub fn inspect<R>(&self, inspect: impl FnOnce(usize) -> R) -> Option<R> {
        // Any address no thread state has while this frame lives.
        let token = 0_u8;
        let me = core::ptr::from_ref(&token).addr();
        let mut guard = self.lock();
        if guard.finalizing {
            return None;
        }
        let holder = if guard.locked { guard.holder } else { 0 };
        #[cfg(target_os = "emscripten")]
        if guard.locked {
            return None;
        }
        #[cfg(not(target_os = "emscripten"))]
        if guard.locked {
            guard.waiting += 1;
            loop {
                self.request_drop();
                let interval = Duration::from_micros(self.interval_us());
                guard = self
                    .released
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                if guard.finalizing {
                    guard.waiting -= 1;
                    self.notify_switched(&guard);
                    return None;
                }
                if !guard.locked {
                    break;
                }
            }
            guard.waiting -= 1;
        }
        guard.locked = true;
        guard.holder = me;
        guard.switches += 1;
        self.notify_switched(&guard);
        drop(guard);
        let result = inspect(holder);
        let mut guard = self.lock();
        self.unlock(&mut guard);
        drop(guard);
        Some(result)
    }

    /// Takes the GIL for `state`, waiting while another thread holds it; after each switch
    /// interval without a hand-over it asks the holder to drop it. Once the interpreter
    /// finalizes, a thread other than the main one never returns from here (it hangs, as
    /// CPython's daemon threads do, gh-87135). The caller then installs `state` in the active
    /// block (`VmThread::activate_thread`).
    pub fn take(&self, state: *const ThreadState) {
        self.take_for(state, 0);
    }

    /// Takes the GIL for `state` on behalf of binding `token` (ADR 0205: while pinned to
    /// another token, waits until unpinned).
    pub fn take_for(&self, state: *const ThreadState, token: usize) {
        if !self.acquire_for(state, token) {
            hang();
        }
        synchronize_instructions();
        HOLDS.with(|holds| holds.set(true));
        self.take_joined(state);
    }

    /// The lock half of [`Self::take`]: waits for the GIL and marks it taken by `state`;
    /// false, without taking it, once the interpreter finalizes and `state` is not its main
    /// thread's.
    fn acquire(&self, state: *const ThreadState) -> bool {
        self.acquire_for(state, 0)
    }

    /// The lock half of [`Self::take_for`]: also respects [`GilState::pin_count`].
    fn acquire_for(&self, state: *const ThreadState, token: usize) -> bool {
        let me = state.addr();
        let mut guard = self.lock();
        if guard.finalizing && me != guard.main {
            return false;
        }
        let blocked = |g: &GilState| g.locked || (g.pin_count > 0 && g.pinned_token != token);
        #[cfg(target_os = "emscripten")]
        assert!(!blocked(&guard), "recursive GIL acquisition on the browser thread");
        #[cfg(not(target_os = "emscripten"))]
        if blocked(&guard) {
            guard.waiting += 1;
            let mut wait_start = Instant::now();
            let mut last_switches = guard.switches;
            loop {
                let interval = Duration::from_micros(self.interval_us());
                let elapsed = wait_start.elapsed();
                if elapsed >= interval {
                    if token != 0 && (guard.holder_token != token || guard.pin_count > 0) {
                        guard.handover_requested = true;
                        self.handover_pending.store(true, Ordering::Release);
                        self.request_drop();
                    } else if guard.switches == last_switches {
                        self.request_drop();
                    }
                    last_switches = guard.switches;
                    wait_start = Instant::now();
                }
                let remaining = interval
                    .saturating_sub(wait_start.elapsed())
                    .max(Duration::from_micros(1));
                let seen = guard.releases;
                let starving = guard.starving == me;
                let signal = if starving {
                    &self.handed
                } else {
                    &self.released
                };
                let (next, _timeout) = signal
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next;
                if starving && guard.locked && guard.holder == me {
                    // A release handed the GIL to this thread (`unlock`), which counted the
                    // switch: it is taken, by this thread, already.
                    break;
                }
                if guard.finalizing && me != guard.main {
                    guard.waiting -= 1;
                    if guard.starving == me {
                        guard.starving = 0;
                    }
                    if guard.waiting == 0 && guard.handover_requested {
                        guard.handover_requested = false;
                        self.handover_pending.store(false, Ordering::Release);
                    }
                    self.notify_switched(&guard);
                    return false;
                }
                if !blocked(&guard) {
                    break;
                }
                // Woken for a release, this thread found the GIL taken again, typically by
                // the thread that released it around a short system call. Such a thread can
                // win every race until the switch interval forces a switch; instead, once this
                // one has been away from the GIL for `SLEEPER` since its last voluntary
                // release (blocked in a call, or waiting here), the next release hands the GIL
                // to it (ADR 0211).
                if token == 0
                    && !starving
                    && guard.starving == 0
                    && guard.releases != seen
                    && RELEASED_AT
                        .with(Cell::get)
                        .is_some_and(|at| at.elapsed() >= SLEEPER)
                {
                    guard.starving = me;
                }
            }
            guard.waiting -= 1;
            if guard.starving == me {
                guard.starving = 0;
            }
        }
        let binding_changed = token != 0 && guard.holder_token != token;
        guard.locked = true;
        if guard.holder != me {
            guard.holder = me;
            guard.switches += 1;
            self.notify_switched(&guard);
        }
        if token != 0 {
            guard.holder_token = token;
        }
        if guard.handover_requested && (binding_changed || guard.waiting == 0) {
            guard.handover_requested = false;
            self.handover_pending.store(false, Ordering::Release);
        }
        true
    }

    /// Assigns a taken GIL to the actual attachment after a temporary claim.
    pub(crate) fn replace_holder(&self, state: *const ThreadState) {
        let mut guard = self.lock();
        guard.holder = state.addr();
        let joined = self.joined.load(Ordering::Acquire);
        if !joined.is_null() {
            // SAFETY: this thread holds the GIL and its joined lock if present.
            let lock = unsafe { &(*joined).lock };
            lock.replace_holder(state);
        }
    }

    /// Releases the GIL that `state` holds. With `forced` and a thread waiting, returns only
    /// once another thread took it (CPython's forced switching).
    pub fn release(&self, state: *const ThreadState, forced: bool) {
        let joined = self.joined.load(Ordering::Acquire);
        if !joined.is_null() {
            // SAFETY: as in `take_joined`: the caller holds this GIL.
            unsafe { (*joined).lock.release(state, forced) };
        }
        HOLDS.with(|holds| holds.set(false));
        // A forced release is a preemption, not a wait: the thread wants the GIL back at once,
        // and handing it over would bring CPython's convoy back (a CPU-bound thread taking the
        // GIL from an I/O-bound one at each of its system calls).
        #[cfg(not(target_os = "emscripten"))]
        RELEASED_AT.with(|at| at.set((!forced).then(Instant::now)));
        let me = state.addr();
        let mut guard = self.lock();
        self.eval_breaker.store(null_mut(), Ordering::Release);
        self.unlock(&mut guard);
        // Never block in forced handover while pinned: the only waiters may belong to other
        // bindings that cannot acquire until the pinning thread restores and unpins.
        if forced && guard.pin_count == 0 && guard.waiting > 0 && guard.holder == me {
            guard.switching += 1;
            while guard.waiting > 0 && guard.holder == me && !guard.locked {
                guard = self
                    .switched
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            guard.switching -= 1;
        }
    }

    /// Ends the current hold. When a waiter lost the race for an earlier release
    /// ([`GilState::starving`]), the GIL goes straight to it: it stays taken, by that thread,
    /// so the releasing thread cannot take it back first. Otherwise it is freed and one waiter
    /// woken. The caller holds the mutex.
    fn unlock(&self, guard: &mut GilState) {
        guard.releases = guard.releases.wrapping_add(1);
        let target = guard.starving;
        if target != 0 && guard.pin_count == 0 && (!guard.finalizing || target == guard.main) {
            guard.starving = 0;
            guard.holder = target;
            guard.switches += 1;
            self.notify_switched(guard);
            self.handed.notify_one();
            return;
        }
        guard.locked = false;
        // Every thread that waits on `released` counted itself in `waiting` in the same
        // critical section where it saw `locked`, before waiting, and uncounts itself only
        // under this mutex after its wait: with `waiting == 0` here, no thread waits or is
        // about to, so no wakeup is lost by skipping the notify (a futex wake syscall).
        // While pinned (`pin_count > 0`), any waiter on this lock belongs to another binding
        // that cannot acquire until `pin_count` returns to 0 (same-binding threads serialize on
        // their own GIL before taking this lock). Skip waking them so they do not spin.
        if guard.waiting > 0 && guard.pin_count == 0 {
            self.released.notify_one();
        }
    }

    /// A holder changed or a contender gave up during finalization.
    fn notify_switched(&self, guard: &GilState) {
        if guard.switching > 0 {
            self.switched.notify_all();
        }
    }

    /// Asks the holder to drop the GIL at its next safepoint.
    #[cfg(not(target_os = "emscripten"))]
    fn request_drop(&self) {
        let poll = self.eval_breaker.load(Ordering::Acquire);
        if !poll.is_null() {
            // SAFETY: requesters hold this GIL's mutex. The holder clears the pointer
            // under that mutex before its block can be unregistered and freed.
            unsafe { (*poll).fetch_or(Thread::POLL_GIL, Ordering::Relaxed) };
        }
    }

    /// Interpreter shutdown: from now on, threads other than the main one that try to take
    /// the GIL hang; threads waiting for it now hang when they wake.
    pub fn set_finalizing(&self) {
        let mut guard = self.lock();
        guard.finalizing = true;
        self.released.notify_all();
        self.handed.notify_all();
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
        self.handed.notify_all();
    }
}

impl Drop for Gil {
    fn drop(&mut self) {
        let joined = *self.joined.get_mut();
        if !joined.is_null() {
            // SAFETY: made by `Box::into_raw` in `join` and owned by this GIL.
            drop(unsafe { Box::from_raw(joined) });
        }
    }
}

/// Never returns: a thread that may no longer run Python waits forever, touching nothing of
/// the interpreter.
fn hang() -> ! {
    #[cfg(target_os = "emscripten")]
    panic!("attempted to attach a thread to a finalizing interpreter in the browser");
    #[cfg(not(target_os = "emscripten"))]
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

#[cfg(test)]
mod join_tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    #[cfg(not(target_os = "emscripten"))]
    use std::thread;
    #[cfg(not(target_os = "emscripten"))]
    use std::time::Duration;

    use super::{Gil, ThreadState};

    /// The token the last [`record`] call received.
    static TAKEN: AtomicUsize = AtomicUsize::new(0);

    /// A joined-lock hook that records its token.
    unsafe fn record(token: usize) {
        TAKEN.store(token, Ordering::SeqCst);
    }

    /// A joined-lock hook that does nothing.
    unsafe fn ignore(_token: usize) {}

    /// A thread-state identity (the GIL only compares addresses).
    fn state(addr: usize) -> *const ThreadState {
        core::ptr::without_provenance(addr)
    }

    #[test]
    fn join_from_joins_a_free_gil_and_frees_both() {
        let (first, maker, other) = (state(0x10), state(0x20), state(0x30));
        let gil = Gil::new(first);
        gil.release(first, false);
        let lock = Arc::new(Gil::new(maker));
        assert!(gil.join_from(Arc::clone(&lock), 7, record, maker));
        assert!(!gil.lock().locked);
        assert!(!lock.lock().locked);
        gil.take(other);
        assert_eq!(TAKEN.load(Ordering::SeqCst), 7);
        assert!(lock.lock().locked);
        assert_eq!(lock.lock().holder, other.addr());
        gil.release(other, false);
        assert!(!lock.lock().locked);
        let left = gil.leave().expect("joined");
        assert!(Arc::ptr_eq(&left, &lock));
    }

    #[test]
    fn join_from_gives_up_on_a_retired_gil() {
        let (first, maker) = (state(0x10), state(0x20));
        let gil = Gil::new(first);
        gil.release(first, false);
        gil.retire();
        let lock = Arc::new(Gil::new(maker));
        assert!(!gil.join_from(Arc::clone(&lock), 1, ignore, maker));
        assert!(lock.lock().locked);
        assert!(gil.leave().is_none());
    }

    #[cfg(not(target_os = "emscripten"))]
    #[test]
    fn join_from_waits_for_the_holder() {
        let (first, maker) = (state(0x10), state(0x20));
        let gil = Arc::new(Gil::new(first));
        let lock = Arc::new(Gil::new(maker));
        let joiner = {
            let (gil, lock) = (Arc::clone(&gil), Arc::clone(&lock));
            thread::spawn(move || gil.join_from(lock, 2, ignore, state(0x20)))
        };
        thread::sleep(Duration::from_millis(30));
        assert!(gil.lock().locked);
        gil.release(first, false);
        assert!(joiner.join().expect("no panic"));
        assert!(!lock.lock().locked);
        assert!(gil.leave().is_some());
    }

    #[cfg(not(target_os = "emscripten"))]
    #[test]
    fn pin_blocks_other_binding_and_allows_same_binding() {
        let (a1, a2, b1) = (state(0x10), state(0x11), state(0x20));
        let capi_lock = Arc::new(Gil::new(a1));
        let gil_a = Arc::new(Gil::new(a1));
        gil_a.join(Arc::clone(&capi_lock), 101, ignore);
        let gil_b = Arc::new(Gil::new(b1));
        gil_b.release(b1, false);
        gil_b.join(Arc::clone(&capi_lock), 202, ignore);

        // Thread a1 pins and detaches.
        assert!(gil_a.pin_joined());
        gil_a.release(a1, false);

        // Binding B waits on the pinned C API lock.
        let entered_b = Arc::new(AtomicUsize::new(0));
        let b_handle = {
            let (gil_b, entered_b) = (Arc::clone(&gil_b), Arc::clone(&entered_b));
            thread::spawn(move || {
                gil_b.take(state(0x20));
                entered_b.store(1, Ordering::SeqCst);
                gil_b.release(state(0x20), false);
            })
        };
        thread::sleep(Duration::from_millis(20));
        assert_eq!(entered_b.load(Ordering::SeqCst), 0);

        // Another thread of binding A (a2) takes A's GIL + C API lock and even does a forced
        // release without deadlocking while B waits on the pinned C API lock.
        gil_a.take(a2);
        assert_eq!(entered_b.load(Ordering::SeqCst), 0);
        gil_a.release(a2, true);
        assert_eq!(entered_b.load(Ordering::SeqCst), 0);

        // Nested pin by a2, then a1 restores and unpins: B must stay blocked until both unpin.
        gil_a.take(a2);
        assert!(gil_a.pin_joined());
        gil_a.release(a2, false);

        gil_a.take(a1);
        gil_a.unpin_joined();
        gil_a.release(a1, false);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(entered_b.load(Ordering::SeqCst), 0);

        gil_a.take(a2);
        gil_a.unpin_joined();
        gil_a.release(a2, false);

        b_handle.join().expect("no panic");
        assert_eq!(entered_b.load(Ordering::SeqCst), 1);

        gil_a.take(a1);
        let _ = gil_a.leave();
        let _ = gil_b.leave();
    }

    #[cfg(not(target_os = "emscripten"))]
    #[test]
    fn pinned_loop_honours_handover_request() {
        let (a1, b1) = (state(0x10), state(0x20));
        let capi_lock = Arc::new(Gil::new(a1));
        capi_lock.set_interval_us(2_000); // 2 ms switch interval
        let gil_a = Arc::new(Gil::new(a1));
        gil_a.join(Arc::clone(&capi_lock), 101, ignore);
        let gil_b = Arc::new(Gil::new(b1));
        gil_b.release(b1, false);
        gil_b.join(Arc::clone(&capi_lock), 202, ignore);

        let b_done = Arc::new(AtomicUsize::new(0));
        let b_handle = {
            let (gil_b, b_done) = (Arc::clone(&gil_b), Arc::clone(&b_done));
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(5));
                gil_b.take(state(0x20));
                b_done.store(1, Ordering::SeqCst);
                gil_b.release(state(0x20), false);
            })
        };

        // Binding A loops short pinned detaches (200 us each) and honours handover_requested
        // before pinning, mirroring save_thread's forced handover.
        let mut handed_over = false;
        for _ in 0..500 {
            if gil_a.joined_handover_requested() {
                gil_a.release(a1, true);
                gil_a.take(a1);
                handed_over = true;
            }
            assert!(gil_a.pin_joined());
            gil_a.release(a1, false);
            thread::sleep(Duration::from_micros(200));
            gil_a.take(a1);
            gil_a.unpin_joined();
            if b_done.load(Ordering::SeqCst) == 1 {
                break;
            }
        }

        b_handle.join().expect("no panic");
        assert_eq!(b_done.load(Ordering::SeqCst), 1);
        assert!(handed_over);

        let _ = gil_a.leave();
        let _ = gil_b.leave();
    }
}

#[cfg(all(test, not(target_os = "emscripten")))]
mod handoff_tests {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{Gil, RELEASED_AT, SLEEPER, ThreadState};

    /// A thread-state identity (the GIL only compares addresses).
    fn state(addr: usize) -> *const ThreadState {
        core::ptr::without_provenance(addr)
    }

    /// The holder's identity in these tests, also the GIL's main thread.
    const HOLDER: usize = 0x10;
    /// The waiting thread's identity.
    const WAITER: usize = 0x20;
    /// A switch interval no test waits out: only hand-overs can let a waiter in.
    const NEVER_US: u64 = 60_000_000;

    /// A GIL `HOLDER` holds, with drop requests out of the picture.
    fn held() -> Arc<Gil> {
        let gil = Arc::new(Gil::new(state(HOLDER)));
        gil.set_interval_us(NEVER_US);
        gil
    }

    /// Waits until a thread waits for `gil`.
    fn until_waited(gil: &Gil) {
        while !gil.has_waiters() {
            thread::yield_now();
        }
    }

    /// Makes the calling thread one that released a GIL voluntarily, and then slept past
    /// [`SLEEPER`] when `slept` (a thread returning from a blocking read) or not (a read that
    /// found data).
    fn as_if_released(slept: bool) {
        RELEASED_AT.with(|at| at.set(Some(Instant::now())));
        if slept {
            thread::sleep(SLEEPER * 2);
        }
    }

    #[test]
    fn a_waiter_that_slept_and_lost_a_race_gets_the_next_release() {
        waiter_gets_the_gil_from_a_looping_holder(true);
    }

    #[test]
    fn a_waiter_that_waited_past_sleeper_for_the_gil_gets_the_next_release() {
        waiter_gets_the_gil_from_a_looping_holder(false);
    }

    /// A waiter that released voluntarily (and slept past [`SLEEPER`] when `slept`) takes the
    /// GIL from a holder that releases and re-takes it in a loop, long before the loop ends.
    fn waiter_gets_the_gil_from_a_looping_holder(slept: bool) {
        let gil = held();
        let rounds = Arc::new(AtomicUsize::new(0));
        let waiter = {
            let (gil, rounds) = (Arc::clone(&gil), Arc::clone(&rounds));
            thread::spawn(move || {
                as_if_released(slept);
                gil.take(state(WAITER));
                let seen = rounds.load(Ordering::SeqCst);
                gil.release(state(WAITER), false);
                seen
            })
        };
        until_waited(&gil);
        // The holder releases around "system calls" that return at once and takes the GIL
        // straight back, faster than a woken waiter can run: without a hand-over the waiter
        // would only get in once the loop ends.
        const LIMIT: usize = 200_000;
        let mut done = 0;
        while !waiter.is_finished() && done < LIMIT {
            gil.release(state(HOLDER), false);
            gil.take(state(HOLDER));
            done += 1;
            rounds.store(done, Ordering::SeqCst);
        }
        gil.release(state(HOLDER), false);
        let seen = waiter.join().expect("no panic");
        assert!(seen < LIMIT / 2, "the waiter got the GIL after {seen} re-takes");
        let guard = gil.lock();
        assert_eq!(guard.starving, 0);
        assert!(!guard.locked);
    }

    #[test]
    fn a_preempted_waiter_is_never_handed_the_gil() {
        let gil = held();
        let stop = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (gil, stop) = (Arc::clone(&gil), Arc::clone(&stop));
            thread::spawn(move || {
                // Only ever released by force, as a CPU-bound thread at the switch interval
                // is: however long it waits, it is not handed the GIL (no convoy).
                while !stop.load(Ordering::SeqCst) {
                    gil.take(state(WAITER));
                    gil.release(state(WAITER), true);
                }
            })
        };
        until_waited(&gil);
        let deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < deadline {
            gil.release(state(HOLDER), false);
            gil.take(state(HOLDER));
            assert_ne!(gil.lock().starving, WAITER);
        }
        stop.store(true, Ordering::SeqCst);
        gil.release(state(HOLDER), false);
        waiter.join().expect("no panic");
        assert_eq!(gil.lock().starving, 0);
    }

    #[test]
    fn a_hand_over_is_the_switch_a_forced_release_waits_for() {
        let gil = held();
        // The waiter lost a race already: the next release is its.
        gil.lock().starving = WAITER;
        let waiter = {
            let gil = Arc::clone(&gil);
            thread::spawn(move || {
                gil.take(state(WAITER));
                gil.release(state(WAITER), false);
            })
        };
        until_waited(&gil);
        let switches = gil.lock().switches;
        gil.release(state(HOLDER), true);
        {
            // Handed over before the release returned: the waiter holds it, or held it last.
            let guard = gil.lock();
            assert!(guard.switches > switches);
            assert_eq!(guard.starving, 0);
            assert_eq!(guard.holder, WAITER);
        }
        gil.take(state(HOLDER));
        waiter.join().expect("no panic");
        assert_eq!(gil.lock().holder, HOLDER);
        gil.release(state(HOLDER), false);
    }

    #[test]
    fn finalization_never_hands_the_gil_to_a_waiting_thread() {
        let gil = held();
        gil.lock().starving = WAITER;
        let waiter = {
            let gil = Arc::clone(&gil);
            thread::spawn(move || gil.acquire(state(WAITER)))
        };
        until_waited(&gil);
        gil.set_finalizing();
        // The main thread (`HOLDER`) may release; the other thread gives up instead of being
        // handed the GIL.
        gil.release(state(HOLDER), false);
        assert!(!waiter.join().expect("no panic"));
        let guard = gil.lock();
        assert_eq!(guard.starving, 0);
        assert_ne!(guard.holder, WAITER);
    }
}
