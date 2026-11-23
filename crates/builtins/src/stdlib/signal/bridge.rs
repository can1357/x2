//! The process-global, async-signal-safe part of `_signal`.
//!
//! POSIX dispositions are process-global. This atomic-only bridge is the explicit
//! exception to per-interpreter state: Python values and saved dispositions live in
//! the owning interpreter. Readers guard the interpreter and its current main thread.

use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, Ordering};

use abi::Thread;
use vm::Interpreter;
use vm::threads::ThreadReaders;

static OWNER: AtomicPtr<Interpreter> = AtomicPtr::new(ptr::null_mut());
static TARGET: AtomicPtr<Interpreter> = AtomicPtr::new(ptr::null_mut());
static PENDING: AtomicU64 = AtomicU64::new(0);
static WAKEUP_FD: AtomicI32 = AtomicI32::new(-1);
static WAKEUP_WARN: AtomicBool = AtomicBool::new(true);
static WAKEUP_ERROR: AtomicI32 = AtomicI32::new(0);

/// Claims process-wide delivery for an interpreter.
pub(super) fn claim(interp: *mut Interpreter) -> bool {
    if OWNER
        .compare_exchange(ptr::null_mut(), interp, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    PENDING.store(0, Ordering::Relaxed);
    WAKEUP_FD.store(-1, Ordering::Relaxed);
    WAKEUP_ERROR.store(0, Ordering::Relaxed);
    TARGET.store(interp, Ordering::SeqCst);
    true
}

/// Tests process-signal ownership without dereferencing the interpreter.
pub(super) fn owns(interp: *mut Interpreter) -> bool {
    OWNER.load(Ordering::SeqCst) == interp
}

/// Unpublishes the owner and waits for in-flight C handlers.
pub(super) fn detach(interp: *mut Interpreter) -> bool {
    if !owns(interp) {
        return false;
    }
    TARGET.store(ptr::null_mut(), Ordering::SeqCst);
    ThreadReaders::synchronize();
    true
}

/// Releases ownership after the old dispositions have been restored.
pub(super) fn release() {
    PENDING.store(0, Ordering::Relaxed);
    WAKEUP_FD.store(-1, Ordering::Relaxed);
    WAKEUP_ERROR.store(0, Ordering::Relaxed);
    OWNER.store(ptr::null_mut(), Ordering::SeqCst);
}

/// Forgets every signal tripped before a `fork`, in the child: CPython's
/// `_PySignal_AfterFork` clears the tripped flags so the parent's signals are not handled
/// twice.
pub(super) fn forget_pending() {
    PENDING.store(0, Ordering::Relaxed);
    WAKEUP_ERROR.store(0, Ordering::Relaxed);
}

/// Atomically consumes one validated signal's coalesced pending flag.
pub(super) fn take(signum: i32) -> bool {
    let bit = signal_bit(signum);
    PENDING.fetch_and(!bit, Ordering::Relaxed) & bit != 0
}

/// Reports whether any signal still needs Python-level delivery.
pub(super) fn pending() -> bool {
    PENDING.load(Ordering::Relaxed) != 0
}

/// Replaces the validated wakeup descriptor and returns its predecessor.
pub(super) fn wakeup(fd: i32, warn: WakeupWarning) -> i32 {
    WAKEUP_WARN.store(warn == WakeupWarning::Enabled, Ordering::Relaxed);
    WAKEUP_FD.swap(fd, Ordering::Relaxed)
}

/// Whether a full wakeup descriptor should be reported as an unraisable error.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WakeupWarning {
    /// Report full-buffer errors as well as other descriptor failures.
    Enabled,
    /// Suppress only EAGAIN/EWOULDBLOCK failures.
    Disabled,
}

/// Takes a descriptor error for reporting outside the C signal handler.
pub(super) fn wakeup_error() -> i32 {
    WAKEUP_ERROR.swap(0, Ordering::Relaxed)
}

const fn signal_bit(signum: i32) -> u64 {
    // Signals are numbered from one; Linux SIGRTMAX (64) uses bit 63.
    1_u64 << (signum - 1)
}

fn errno_slot() -> *mut libc::c_int {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: __error returns this native thread's writable errno slot.
        unsafe { libc::__error() }
    }
    #[cfg(any(target_os = "linux", target_os = "emscripten"))]
    {
        // SAFETY: __errno_location returns this native thread's writable errno slot.
        unsafe { libc::__errno_location() }
    }
}

/// Reads errno without allocation or non-signal-safe Rust runtime operations.
pub(super) fn errno() -> i32 {
    // SAFETY: both platform accessors return the current thread's valid errno slot.
    unsafe { *errno_slot() }
}

/// Trips a validated signal (1..NSIG), requests a safe point and wakes its FD.
pub(super) fn trip(signum: i32) {
    let _reader = ThreadReaders::enter();
    let interp = TARGET.load(Ordering::SeqCst);
    if !interp.is_null() {
        PENDING.fetch_or(signal_bit(signum), Ordering::Relaxed);
        // SAFETY: the read guard keeps the published interpreter and its main state alive.
        unsafe {
            let main = (*interp).threads().main();
            if !main.is_null() {
                let th = (*main).thread();
                (*th).poll.fetch_or(Thread::POLL_SIGNAL, Ordering::Relaxed);
                // Wake this same main thread if it is parked in a native wait.
                (*main).wake_signal();
            }
        }
        let fd = WAKEUP_FD.load(Ordering::Relaxed);
        if fd != -1 {
            let byte = signum as u8;
            loop {
                // SAFETY: a one-byte write is async-signal-safe; invalid/closed
                // descriptors produce an error, never an invalid memory access.
                if unsafe { libc::write(fd, (&raw const byte).cast(), 1) } >= 0 {
                    break;
                }
                let error = errno();
                if error == libc::EINTR {
                    continue;
                }
                if WAKEUP_WARN.load(Ordering::Relaxed)
                    || error != libc::EAGAIN && error != libc::EWOULDBLOCK
                {
                    WAKEUP_ERROR.store(error, Ordering::Relaxed);
                }
                break;
            }
        }
    }
}

/// Async-signal-safe entry point: only atomics, errno access and write(2).
pub(super) extern "C" fn handler(signum: libc::c_int) {
    let slot = errno_slot();
    // SAFETY: the platform accessor returns the current native thread's errno slot.
    let saved_errno = unsafe { *slot };
    if (1..super::NSIG).contains(&signum) {
        trip(signum);
    }
    // SAFETY: asynchronous handlers must preserve the interrupted C operation's errno.
    unsafe { *slot = saved_errno };
}
