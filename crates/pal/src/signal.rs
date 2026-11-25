//! What a fatal-signal handler needs to know about how its signal arrived, and the signal
//! that wakes one blocked thread ([`kick`]).

pub mod kick;

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};

/// Set by [`suppress_crash_report`].
static SUPPRESSED: AtomicBool = AtomicBool::new(false);

/// Marks the coming fatal signal as deliberate (`faulthandler._sigsegv()` and its siblings,
/// CPython's `faulthandler_suppress_crash_report`): crash handlers let it end the process
/// without a report.
pub fn suppress_crash_report() {
    SUPPRESSED.store(true, Ordering::Relaxed);
}

/// Whether [`suppress_crash_report`] was called.
pub fn crash_report_suppressed() -> bool {
    SUPPRESSED.load(Ordering::Relaxed)
}

/// Whether the fatal signal a handler received (`SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`,
/// `SIGTRAP`, `SIGABRT`) was sent (`kill`, `raise`, `abort`, `pthread_kill`, `sigqueue`)
/// rather than raised by a faulting instruction.
///
/// Linux reports a sent signal as `SI_USER` (0) or a negative code (`SI_QUEUE`, `SI_TKILL`,
/// …). Darwin's `<sys/signal.h>` names `SI_USER` … `SI_MESGQ` 0x10001–0x10005, but its
/// `kill()` and `raise()` deliver a `SIGSEGV`/`SIGBUS` with a fault code (`SEGV_ACCERR`,
/// `BUS_ADRALN`), no sender and no address, like a fault at address 0, and a `SIGILL` with a
/// fault code (`ILL_ILLTRP`) and the interrupted pc as its address, like an illegal instruction
/// there (`SIGFPE`, `SIGTRAP` and `SIGABRT` arrive with code 0); what tells them apart is where
/// the thread stopped: right after the system call instruction that sent the signal. A signal
/// another process sends interrupts some thread anywhere and counts as a fault there.
///
/// # Safety
/// `info` and `context` are the arguments the kernel passed to an `SA_SIGINFO` handler.
#[cfg_attr(
    not(target_vendor = "apple"),
    expect(clippy::missing_const_for_fn, reason = "Darwin reads the interrupted code")
)]
pub unsafe fn sent(info: *const libc::siginfo_t, context: *const c_void) -> bool {
    // SAFETY: caller contract.
    let info = unsafe { &*info };
    let code = info.si_code;
    cfg_select! {
        target_vendor = "apple" => {
            if code <= 0 || matches!(code, 0x10001..=0x10005) {
                return true;
            }
            // SAFETY: caller contract.
            let pc = unsafe { interrupted_pc(context) };
            let address = info.si_addr.addr() as u64;
            (address == 0 || address == pc) && after_system_call(pc)
        }
        _ => {
            let _ = context;
            code <= 0
        }
    }
}

/// The program counter of the machine context a signal interrupted.
///
/// # Safety
/// `context` is a Darwin `ucontext_t` with its machine context filled in.
#[cfg(target_vendor = "apple")]
unsafe fn interrupted_pc(context: *const c_void) -> u64 {
    // SAFETY: caller contract.
    let state = unsafe { &(*(*context.cast::<libc::ucontext_t>()).uc_mcontext).__ss };
    cfg_select! {
        target_arch = "aarch64" => state.__pc,
        _ => state.__rip,
    }
}

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    fn mach_vm_read_overwrite(
        task: u32,
        address: u64,
        size: u64,
        data: u64,
        actual: *mut u64,
    ) -> i32;
    /// The task port of this process (`mach_task_self()` is a C macro reading it).
    static mach_task_self_: u32;
}

/// Whether the instruction ending at `pc` is the system call instruction (`svc #0x80`,
/// `syscall`). The bytes are copied by the kernel, so a wild `pc` reads as "no".
#[cfg(target_vendor = "apple")]
fn after_system_call(pc: u64) -> bool {
    let (len, call): (u64, &[u8]) = cfg_select! {
        target_arch = "aarch64" => (4, &0xd400_1001_u32.to_le_bytes()),
        _ => (2, &[0x0f, 0x05]),
    };
    let mut bytes = [0_u8; 4];
    let mut actual = 0;
    let Some(start) = pc.checked_sub(len) else {
        return false;
    };
    // SAFETY: the destination holds `len` bytes; Mach validates the source range.
    let result = unsafe {
        mach_vm_read_overwrite(
            mach_task_self_,
            start,
            len,
            bytes.as_mut_ptr().addr() as u64,
            &raw mut actual,
        )
    };
    result == 0 && actual == len && bytes[..len as usize] == *call
}
