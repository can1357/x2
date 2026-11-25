//! The thread-directed signal that ends a blocking system call for `_x2.interrupt`
//! (ADR 0209).
//!
//! [`send`] delivers [`SIGNAL`] to one thread. Its handler is installed without `SA_RESTART`,
//! so the system call the thread is blocked in fails with `EINTR`. The handler swallows the
//! signals [`send`] directed at the receiving thread, which it counts per thread; every other
//! delivery goes to the disposition the process set through [`sigaction`]: the `signal`
//! module's handler, a C handler, or the default, which ignores the signal.

use core::ffi::{c_int, c_void};
use core::hint::spin_loop;
use core::mem;
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering, fence};
use std::sync::{Mutex, PoisonError};

/// `SIGURG`: its default action ignores it and programs rarely handle it, which is also why
/// the Go runtime preempts goroutines with it.
pub const SIGNAL: c_int = libc::SIGURG;

/// A thread [`send`] can signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target(libc::pthread_t);

// SAFETY: a `pthread_t` is an opaque handle; any thread may pass it to `pthread_kill`.
unsafe impl Send for Target {}
// SAFETY: as for `Send`; the handle is never dereferenced here.
unsafe impl Sync for Target {}

impl Target {
    /// The calling thread.
    pub fn current() -> Self {
        // SAFETY: `pthread_self` has no preconditions.
        Self(unsafe { libc::pthread_self() })
    }
}

/// The signals [`send`] directed at one thread that its handler has not received yet.
struct Outstanding {
    /// The thread's handle as an integer; 0 while the slot is free. Claimed under [`CLAIM`]
    /// and freed by its own thread ([`forget_current`]): the handler finds it without a lock.
    thread: AtomicUsize,
    count: AtomicU32,
}

/// How many threads [`send`] can have signalled without [`forget_current`] since.
const SLOTS: usize = 256;
/// One slot per thread [`send`] signalled.
static OUTSTANDING: [Outstanding; SLOTS] = [const {
    Outstanding {
        thread: AtomicUsize::new(0),
        count: AtomicU32::new(0),
    }
}; SLOTS];
/// Serializes claiming [`OUTSTANDING`] slots.
static CLAIM: Mutex<()> = Mutex::new(());

/// The disposition the handler forwards other deliveries to, as a sequence lock: odd while
/// [`publish`] rewrites [`FORWARD_HANDLER`] and [`FORWARD_FLAGS`].
static FORWARD_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
/// `sa_sigaction` of the forwarded disposition.
static FORWARD_HANDLER: AtomicUsize = AtomicUsize::new(libc::SIG_DFL);
/// `sa_flags` of the forwarded disposition.
static FORWARD_FLAGS: AtomicI32 = AtomicI32::new(0);
/// The full disposition [`sigaction`] reports for [`SIGNAL`]; `None` until the handler is
/// installed, when [`sigaction`] passes through to the OS.
static DISPOSITION: Mutex<Option<libc::sigaction>> = Mutex::new(None);

/// `sigaction(2)`, except that once [`send`] installed its handler, [`SIGNAL`]'s disposition
/// is the one the handler forwards to: `act` replaces it and `old` receives it, while the OS
/// keeps the handler.
///
/// # Safety
/// As `sigaction(2)`: `act` and `old` are null or valid.
pub unsafe fn sigaction(
    signum: c_int,
    act: *const libc::sigaction,
    old: *mut libc::sigaction,
) -> c_int {
    if signum != SIGNAL {
        // SAFETY: caller contract.
        return unsafe { libc::sigaction(signum, act, old) };
    }
    let mut disposition = DISPOSITION.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(saved) = disposition.as_mut() else {
        // SAFETY: caller contract.
        return unsafe { libc::sigaction(signum, act, old) };
    };
    // SAFETY: caller contract.
    unsafe {
        if !old.is_null() {
            *old = *saved;
        }
        if let Some(act) = act.as_ref() {
            *saved = *act;
            publish(act);
        }
    }
    0
}

/// Makes `action` the disposition the handler forwards to. Callers hold [`DISPOSITION`].
fn publish(action: &libc::sigaction) {
    // The handler spins while the sequence is odd: it must not interrupt this thread then.
    // SAFETY: zeroed signal sets are valid storage; both are initialised before use.
    let (mut block, mut previous): (libc::sigset_t, libc::sigset_t) =
        unsafe { (mem::zeroed(), mem::zeroed()) };
    // SAFETY: both sets are writable; blocking one signal of the calling thread.
    unsafe {
        libc::sigemptyset(&raw mut block);
        libc::sigaddset(&raw mut block, SIGNAL);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const block, &raw mut previous);
    }
    let sequence = FORWARD_SEQUENCE.load(Ordering::Relaxed);
    FORWARD_SEQUENCE.store(sequence.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    FORWARD_HANDLER.store(action.sa_sigaction, Ordering::Relaxed);
    FORWARD_FLAGS.store(action.sa_flags, Ordering::Relaxed);
    FORWARD_SEQUENCE.store(sequence.wrapping_add(2), Ordering::Release);
    // SAFETY: restores the mask saved above.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const previous, ptr::null_mut()) };
}

/// The forwarded disposition's handler and flags, read consistently.
fn forward() -> (libc::sighandler_t, c_int) {
    loop {
        let sequence = FORWARD_SEQUENCE.load(Ordering::Acquire);
        if sequence & 1 != 0 {
            spin_loop();
            continue;
        }
        let handler = FORWARD_HANDLER.load(Ordering::Relaxed);
        let flags = FORWARD_FLAGS.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        if FORWARD_SEQUENCE.load(Ordering::Relaxed) == sequence {
            return (handler, flags);
        }
    }
}

/// Installs the handler unless it is; false when `sigaction` fails.
fn install() -> bool {
    let mut disposition = DISPOSITION.lock().unwrap_or_else(PoisonError::into_inner);
    if disposition.is_some() {
        return true;
    }
    // SAFETY: zeroed `sigaction` records are valid; the handler's mask is initialised below.
    let (mut ours, mut previous): (libc::sigaction, libc::sigaction) =
        unsafe { (mem::zeroed(), mem::zeroed()) };
    // SAFETY: `previous` is writable; a null action only reads the disposition.
    if unsafe { libc::sigaction(SIGNAL, ptr::null(), &raw mut previous) } != 0 {
        return false;
    }
    publish(&previous);
    ours.sa_sigaction = handler as *const () as libc::sighandler_t;
    ours.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    // SAFETY: `ours.sa_mask` is writable; the action is complete.
    let installed = unsafe {
        libc::sigemptyset(&raw mut ours.sa_mask);
        libc::sigaction(SIGNAL, &raw const ours, &raw mut previous)
    };
    if installed != 0 {
        return false;
    }
    publish(&previous);
    *disposition = Some(previous);
    true
}

/// The slot of `thread`, claimed on first use; `None` when every slot is taken.
fn slot(thread: usize) -> Option<&'static Outstanding> {
    let _claiming = CLAIM.lock().unwrap_or_else(PoisonError::into_inner);
    let mut free = None;
    for slot in &OUTSTANDING {
        match slot.thread.load(Ordering::Relaxed) {
            0 => {
                free.get_or_insert(slot);
            }
            claimed if claimed == thread => return Some(slot),
            _ => {}
        }
    }
    let slot = free?;
    slot.thread.store(thread, Ordering::Release);
    Some(slot)
}

/// `thread` as an [`Outstanding::thread`] key.
#[allow(
    clippy::unnecessary_cast,
    reason = "`pthread_t` is `usize` on Darwin but `c_ulong` on Linux"
)]
const fn key(thread: libc::pthread_t) -> usize {
    thread as usize
}

/// Takes one from `count` if it is positive; whether it was.
fn take_one(count: &AtomicU32) -> bool {
    count
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
        .is_ok()
}

/// Sends [`SIGNAL`] to `target`, installing the handler first; false when that fails, the
/// slots are exhausted or `pthread_kill` fails.
///
/// # Safety
/// `target` is a live thread of this process.
pub unsafe fn send(target: Target) -> bool {
    if !install() {
        return false;
    }
    let Some(slot) = slot(key(target.0)) else {
        return false;
    };
    slot.count.fetch_add(1, Ordering::AcqRel);
    // SAFETY: caller contract.
    if unsafe { libc::pthread_kill(target.0, SIGNAL) } != 0 {
        take_one(&slot.count);
        return false;
    }
    true
}

/// Frees the calling thread's slot once every signal [`send`] directed at it has arrived.
/// Call it when no [`send`] to the thread can start until it becomes a target again.
pub fn forget_current() {
    // SAFETY: `pthread_self` has no preconditions.
    let me = key(unsafe { libc::pthread_self() });
    let _claiming = CLAIM.lock().unwrap_or_else(PoisonError::into_inner);
    // Only this thread's handler takes from its count, and no `send` adds to it now, so a
    // zero count stays zero and no delivery is still to come.
    if let Some(slot) = OUTSTANDING
        .iter()
        .find(|slot| slot.thread.load(Ordering::Relaxed) == me)
        && slot.count.load(Ordering::Acquire) == 0
    {
        slot.thread.store(0, Ordering::Release);
    }
}

/// Swallows a delivery [`send`] directed at the receiving thread, else forwards it.
extern "C" fn handler(signum: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    // SAFETY: `pthread_self` reads the thread pointer; it is async-signal-safe in practice
    // on every supported libc.
    let me = key(unsafe { libc::pthread_self() });
    if let Some(slot) = OUTSTANDING
        .iter()
        .find(|slot| slot.thread.load(Ordering::Acquire) == me)
        && take_one(&slot.count)
    {
        return;
    }
    let (handler, flags) = forward();
    // `SIG_DFL` ignores `SIGURG`.
    if handler == libc::SIG_DFL || handler == libc::SIG_IGN {
        return;
    }
    // SAFETY: a handler other than `SIG_DFL`/`SIG_IGN` is a function of the shape its flags
    // name, installed by whoever set the disposition.
    unsafe {
        if flags & libc::SA_SIGINFO != 0 {
            let function = mem::transmute::<
                libc::sighandler_t,
                extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void),
            >(handler);
            function(signum, info, context);
        } else {
            let function = mem::transmute::<libc::sighandler_t, extern "C" fn(c_int)>(handler);
            function(signum);
        }
    }
}
