//! `SIGSEGV`/`SIGBUS` sent by `kill()` (or `raise`, `sigqueue`): the default action.
//!
//! Rust's runtime handles both signals for its stack-overflow guard; for anything but a guard
//! page fault it restores the default disposition and returns, so that the faulting
//! instruction runs again and ends the process. A sent signal re-runs nothing, so it would be
//! lost, where CPython (no handler) is killed by it. [`install`] puts a forwarder in front of
//! the runtime's handler: a sent signal ends the process with the default action, a real fault
//! goes to the handler it replaced. `faulthandler.enable()` installs its own handlers over it
//! and restores it on `disable()`.

use core::ffi::{c_int, c_void};
use core::{mem, ptr};
use std::sync::{Once, OnceLock};

/// The forwarded signals, in [`PREVIOUS`] order.
const SIGNALS: [c_int; 2] = [libc::SIGSEGV, libc::SIGBUS];

/// The handler each forwarded signal had before [`install`].
static PREVIOUS: [OnceLock<libc::sigaction>; 2] = [OnceLock::new(), OnceLock::new()];

/// Whether `code` (`si_code`) marks a signal some process sent rather than a fault.
const fn sent(code: c_int) -> bool {
    if cfg!(target_vendor = "apple") {
        // `SI_USER` … `SI_MESGQ` in `<sys/signal.h>`.
        matches!(code, 0x10001..=0x10005)
    } else {
        // `SI_USER` (0) and the negative codes (`SI_QUEUE`, `SI_TKILL`, …); faults are positive.
        code <= 0
    }
}

/// Installs the forwarder for both signals, once per process, over a handler that is neither
/// the default nor `SIG_IGN` (with those, a sent signal already does what CPython's does).
pub(super) fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for (index, &signum) in SIGNALS.iter().enumerate() {
            // SAFETY: reading and replacing the disposition of a valid signal; `ours` is
            // fully initialised before it is installed.
            unsafe {
                let mut previous: libc::sigaction = mem::zeroed();
                if libc::sigaction(signum, ptr::null(), &raw mut previous) != 0
                    || previous.sa_sigaction == libc::SIG_DFL
                    || previous.sa_sigaction == libc::SIG_IGN
                    || PREVIOUS[index].set(previous).is_err()
                {
                    continue;
                }
                let mut ours: libc::sigaction = mem::zeroed();
                ours.sa_sigaction = forward as *const () as libc::sighandler_t;
                ours.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                libc::sigemptyset(&raw mut ours.sa_mask);
                libc::sigaction(signum, &raw const ours, ptr::null_mut());
            }
        }
    });
}

/// The forwarder: the default action for a sent signal, the previous handler for a fault.
extern "C" fn forward(signum: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let previous = SIGNALS
        .iter()
        .position(|&number| number == signum)
        .and_then(|index| PREVIOUS[index].get());
    // SAFETY: the kernel passes a valid `siginfo_t` to an `SA_SIGINFO` handler.
    let code = unsafe { (*info).si_code };
    let Some(previous) = previous.filter(|_| !sent(code)) else {
        // SAFETY: async-signal-safe calls; the signal stays blocked until this handler
        // returns, then the default action ends the process.
        unsafe {
            libc::signal(signum, libc::SIG_DFL);
            libc::raise(signum);
        }
        return;
    };
    if previous.sa_flags & libc::SA_SIGINFO != 0 {
        // SAFETY: an `SA_SIGINFO` disposition holds a three-argument handler.
        let handler = unsafe {
            mem::transmute::<
                libc::sighandler_t,
                extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void),
            >(previous.sa_sigaction)
        };
        handler(signum, info, context);
    } else {
        // SAFETY: a plain disposition other than `SIG_DFL`/`SIG_IGN` (excluded at install)
        // holds a one-argument handler.
        let handler = unsafe {
            mem::transmute::<libc::sighandler_t, extern "C" fn(c_int)>(previous.sa_sigaction)
        };
        handler(signum);
    }
}
