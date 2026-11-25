//! Linux x86-64 single-stepping: a tagged SIGTRAP starts the trace in its saved context.
//!
//! The processor traps **after** the instruction, so the handler records the RIP it armed,
//! not the RIP in the resulting #DB. A REP string instruction can trap between iterations;
//! it counts once, when RIP advances. Stop before instructions for which TF cannot supply
//! this boundary, such as SYSCALL (the first trap can be after another user instruction).

use std::arch::asm;
use std::cell::UnsafeCell;
use std::mem::{self, MaybeUninit};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{slice, thread};

use super::{QUIET, Stop};

pub(super) type Thread = libc::pthread_t;

const TRAP_FLAG: libc::greg_t = 1 << 8;
const TRAP_MASK: u64 = 1 << (libc::SIGTRAP - 1);
const POLL: Duration = Duration::from_millis(1);

// `step` is one-shot, and x2 exits after it. Keep the previous disposition available even
// to a handler on another thread that the kernel dispatched just before we restored it.
static SESSION: OnceLock<Session> = OnceLock::new();

struct Session {
    target: Thread,
    pid: libc::pid_t,
    old: libc::sigaction,
    progress: AtomicUsize,
    cancel: AtomicBool,
    done: AtomicBool,
    capture: UnsafeCell<Capture>,
}

struct Capture {
    out: *mut u64,
    count: usize,
    written: usize,
    saved_mask: Option<u64>,
    pc: u64,
    repeat: bool,
    result: Result<(), Stop>,
}

// SAFETY: Only the target's handler accesses `capture` until it publishes `done` and gives
// up access. SIGTRAP is masked in the handler; an old handler is called only after releasing
// the capture borrow. The caller keeps `out` alive until `done` or process exit.
unsafe impl Sync for Session {}
// SAFETY: Moving the session to its static slot does not change the capture buffer's lifetime.
unsafe impl Send for Session {}

unsafe extern "C" {
    fn pthread_sigqueue(thread: Thread, signum: libc::c_int, value: libc::sigval) -> libc::c_int;
}

pub(super) fn current() -> Thread {
    // SAFETY: The VM's initial thread stays live for the process lifetime.
    unsafe { libc::pthread_self() }
}

/// The ELF load bias is `dlpi_addr`, not necessarily the mapping base from `dladdr`.
pub(super) fn slide(pc: u64, _info: &libc::Dl_info) -> u64 {
    let mut lookup = (pc, 0);
    // SAFETY: The callback receives this tuple only for the duration of the call.
    unsafe { libc::dl_iterate_phdr(Some(find_image), (&raw mut lookup).cast()) };
    lookup.1
}

unsafe extern "C" fn find_image(
    image: *mut libc::dl_phdr_info,
    _size: usize,
    data: *mut libc::c_void,
) -> libc::c_int {
    // SAFETY: These are the loader's image metadata and the tuple supplied by `slide`.
    let (image, lookup) = unsafe { (&*image, &mut *data.cast::<(u64, u64)>()) };
    for index in 0..usize::from(image.dlpi_phnum) {
        // SAFETY: The loader provides `dlpi_phnum` live program headers.
        let header = unsafe { &*image.dlpi_phdr.add(index) };
        if header.p_type == libc::PT_LOAD
            && lookup
                .0
                .wrapping_sub(image.dlpi_addr.wrapping_add(header.p_vaddr))
                < header.p_memsz
        {
            lookup.1 = image.dlpi_addr;
            return 1;
        }
    }
    0
}

pub(super) fn step(target: Thread, pcs: &mut Vec<u64>, count: usize) -> Result<(), Stop> {
    let count = count.saturating_sub(pcs.len());
    if count == 0 {
        return Ok(());
    }
    pcs.reserve(count);
    let old = trap_action()?;
    if old.sa_flags & libc::SA_RESETHAND != 0 {
        return Err(Stop::Call(
            "lease SIGTRAP with SA_RESETHAND",
            -i64::from(libc::EBUSY),
        ));
    }
    // SAFETY: `getpid` has no preconditions.
    let pid = unsafe { libc::getpid() };
    if SESSION
        .set(Session {
            target,
            pid,
            old,
            progress: AtomicUsize::new(0),
            cancel: AtomicBool::new(false),
            done: AtomicBool::new(false),
            capture: UnsafeCell::new(Capture {
                out: pcs.spare_capacity_mut().as_mut_ptr().cast(),
                count,
                written: 0,
                saved_mask: None,
                pc: 0,
                repeat: false,
                result: Ok(()),
            }),
        })
        .is_err()
    {
        return Err(Stop::Call("lease SIGTRAP twice", -i64::from(libc::EBUSY)));
    }
    let session = SESSION.get().expect("published step session");
    let mut ours = old;
    ours.sa_sigaction = trap as *const () as usize;
    ours.sa_flags = libc::SA_SIGINFO | (old.sa_flags & (libc::SA_RESTART | libc::SA_ONSTACK));
    if matches!(old.sa_sigaction, libc::SIG_DFL | libc::SIG_IGN) {
        ours.sa_flags |= libc::SA_RESTART;
    }
    // SAFETY: Plain C storage. `sigaction` fills it with the disposition it replaced.
    let mut replaced: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: Both action pointers refer to live storage.
    if unsafe { libc::sigaction(libc::SIGTRAP, &raw const ours, &raw mut replaced) } != 0 {
        return Err(last_error("sigaction(SIGTRAP)"));
    }
    if !same_action(&old, &replaced) {
        abort(b"x2: --steps: SIGTRAP disposition changed during setup\n");
    }
    // SAFETY: The target is the live VM thread; the value only tags our queued signal.
    let sent = unsafe {
        pthread_sigqueue(
            target,
            libc::SIGTRAP,
            libc::sigval {
                sival_ptr: token(session),
            },
        )
    };
    // No tagged signal was queued on failure.
    if sent != 0 {
        session.done.store(true, Ordering::Release);
        restore(&old);
        return Err(Stop::Call("pthread_sigqueue(SIGTRAP)", -i64::from(sent)));
    }

    let mut progress = 0;
    let mut since = Instant::now();
    let mut cancelled = false;
    while !session.done.load(Ordering::Acquire) {
        let observed = session.progress.load(Ordering::Relaxed);
        if !cancelled && observed != progress {
            progress = observed;
            since = Instant::now();
        } else if since.elapsed() >= QUIET {
            if cancelled {
                abort(b"x2: --steps: target did not acknowledge SIGTRAP; cannot safely disarm\n");
            }
            // The outstanding kick or the next trace can acknowledge cancellation. Do not
            // send a second kick: it could arrive after the acknowledgement and restoration.
            session.cancel.store(true, Ordering::Relaxed);
            cancelled = true;
            since = Instant::now();
        }
        thread::sleep(POLL);
    }
    restore(&old);
    // SAFETY: `done` publishes the capture's result and rules out all later buffer writes.
    let capture = unsafe { &*session.capture.get() };
    // SAFETY: The target initialized this many entries in the vector's spare capacity.
    unsafe { pcs.set_len(pcs.len() + capture.written) };
    capture.result
}

fn trap_action() -> Result<libc::sigaction, Stop> {
    // SAFETY: Plain C storage for `sigaction` to fill; the null argument only queries.
    unsafe {
        let mut action = mem::zeroed();
        if libc::sigaction(libc::SIGTRAP, ptr::null(), &raw mut action) == 0 {
            Ok(action)
        } else {
            Err(last_error("sigaction(SIGTRAP)"))
        }
    }
}

fn last_error(call: &'static str) -> Stop {
    // SAFETY: `__errno_location` returns this thread's errno slot.
    Stop::Call(call, -i64::from(unsafe { *libc::__errno_location() }))
}

fn action_mask(action: &libc::sigaction) -> u64 {
    // SAFETY: The first aligned word of glibc's sigset_t is the kernel's 64-bit mask.
    unsafe { (&raw const action.sa_mask).cast::<u64>().read() }
}

fn same_action(a: &libc::sigaction, b: &libc::sigaction) -> bool {
    a.sa_sigaction == b.sa_sigaction && a.sa_flags == b.sa_flags && action_mask(a) == action_mask(b)
}

fn restore(old: &libc::sigaction) {
    if let Ok(action) = trap_action() {
        // Forwarding a fatal trap may have already installed SIG_DFL. Linux also forces
        // synchronous traps to SIG_DFL when the previous disposition was SIG_IGN.
        if same_action(&action, old)
            || (action.sa_sigaction == libc::SIG_DFL
                && matches!(old.sa_sigaction, libc::SIG_DFL | libc::SIG_IGN))
        {
            return;
        }
        // SAFETY: `old` is the prior disposition returned by `sigaction`.
        if action.sa_sigaction == trap as *const () as usize
            && unsafe { libc::sigaction(libc::SIGTRAP, old, ptr::null_mut()) } == 0
        {
            return;
        }
    }
    abort(b"x2: --steps: cannot restore the SIGTRAP disposition\n");
}

fn token(session: &Session) -> *mut libc::c_void {
    ptr::from_ref(session).cast_mut().cast()
}

extern "C" fn trap(signum: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    let Some(session) = SESSION.get() else {
        abort(b"x2: --steps: SIGTRAP without a capture session\n");
    };
    let frame = context.cast::<libc::ucontext_t>();
    // SAFETY: Linux passes a siginfo and ucontext to our SA_SIGINFO handler. The capture is
    // private to the target while `done` is false, and the same signal cannot nest here.
    unsafe {
        if current() == session.target && !session.done.load(Ordering::Acquire) {
            match handle(session, &mut *session.capture.get(), &*info, frame) {
                Action::Continue => return,
                Action::Done { forward } => {
                    session.done.store(true, Ordering::Release);
                    if !forward {
                        return;
                    }
                }
                Action::Forward => {}
            }
        }
        forward_trap(session, signum, info, frame);
    }
}

enum Action {
    Continue,
    Done { forward: bool },
    Forward,
}

/// # Safety
/// `frame` is a live x86-64 signal frame. `capture` is exclusively owned by this handler.
unsafe fn handle(
    session: &Session,
    capture: &mut Capture,
    info: &libc::siginfo_t,
    frame: *mut libc::ucontext_t,
) -> Action {
    // SAFETY: Only reference fields that exist in the kernel frame. The full glibc ucontext
    // is larger than the kernel frame; in particular the kernel mask is just one word.
    let (regs, mask) = unsafe {
        (
            &mut (*frame).uc_mcontext.gregs,
            &mut *(&raw mut (*frame).uc_sigmask).cast::<u64>(),
        )
    };
    let rip = regs[libc::REG_RIP as usize] as u64;
    let cs = regs[libc::REG_CSGSFS as usize] as u16;
    let flags = &mut regs[libc::REG_EFL as usize];
    if capture.saved_mask.is_none() {
        // SAFETY: SI_QUEUE makes the sender and sigval fields valid.
        let kick = info.si_code == libc::SI_QUEUE
            && unsafe {
                info.si_pid() == session.pid && info.si_value().sival_ptr == token(session)
            };
        if !kick {
            return Action::Forward;
        }
        if session.cancel.load(Ordering::Relaxed) {
            capture.result = Err(Stop::Quiet);
        } else if *flags & TRAP_FLAG != 0 {
            capture.result = Err(Stop::Call(
                "lease the trap flag while already set",
                -i64::from(libc::EBUSY),
            ));
        } else if let Err(stop) = capture.prepare(session.pid, rip, cs) {
            capture.result = Err(stop);
        } else {
            capture.saved_mask = Some(*mask);
            // Defer other signals until disarmed; their handlers otherwise run with TF off.
            *mask = !TRAP_MASK;
            *flags |= TRAP_FLAG;
            return Action::Continue;
        }
        return Action::Done { forward: false };
    }

    let forward = info.si_code != libc::TRAP_TRACE;
    let result = if forward {
        Err(Stop::Call(
            "unexpected SIGTRAP while stepping",
            i64::from(info.si_code),
        ))
    } else if *flags & TRAP_FLAG == 0 {
        Err(unsupported("single-step after loss of the trap flag"))
    } else {
        // Update activity even for a partial iteration of a REP instruction. Only the
        // target writes the counter, so no locked read-modify-write is needed.
        session.progress.store(
            session.progress.load(Ordering::Relaxed).wrapping_add(1),
            Ordering::Relaxed,
        );
        let completed = !capture.repeat || rip != capture.pc;
        if completed {
            // SAFETY: One handler writes this preallocated prefix, at most `count` entries.
            unsafe { capture.out.add(capture.written).write(capture.pc) };
            capture.written += 1;
        }
        if capture.written == capture.count {
            Ok(())
        } else if session.cancel.load(Ordering::Relaxed) {
            Err(Stop::Quiet)
        } else if !completed {
            return Action::Continue;
        } else {
            match capture.prepare(session.pid, rip, cs) {
                Ok(()) => return Action::Continue,
                Err(stop) => Err(stop),
            }
        }
    };
    if let Some(original) = capture.saved_mask.take() {
        *mask = original;
    }
    *flags &= !TRAP_FLAG;
    capture.result = result;
    Action::Done { forward }
}

impl Capture {
    fn prepare(&mut self, pid: libc::pid_t, pc: u64, cs: u16) -> Result<(), Stop> {
        if cs != 0x33 {
            return Err(unsupported("single-step outside native 64-bit code"));
        }
        let mut buffer = MaybeUninit::<[u8; 15]>::uninit();
        let local = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: 15,
        };
        let remote = libc::iovec {
            iov_base: pc as *mut libc::c_void,
            iov_len: 15,
        };
        // SAFETY: The iovecs are live, `local` points to writable storage, and the kernel
        // checks the remote instruction mapping. A branch can have left RIP unmapped.
        let read = unsafe {
            syscall(
                libc::SYS_process_vm_readv,
                [
                    pid as usize,
                    (&raw const local).addr(),
                    1,
                    (&raw const remote).addr(),
                    1,
                    0,
                ],
            )
        };
        if read <= 0 {
            return Err(Stop::Call("process_vm_readv (step opcode)", read as i64));
        }
        // SAFETY: The syscall returned the number of bytes it initialized (at most 15).
        let mut bytes =
            unsafe { slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), read as usize) };
        let mut rep = false;
        while let [
            prefix @ (0x26 | 0x2e | 0x36 | 0x3e | 0x40..=0x4f | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3),
            rest @ ..,
        ] = bytes
        {
            rep |= matches!(prefix, 0xf2 | 0xf3);
            bytes = rest;
        }
        match bytes {
            [0x0f, 0x05 | 0x07 | 0x34 | 0x35, ..] | [0xcd, ..] => {
                return Err(unsupported("single-step across a system call or interrupt"));
            }
            [0x0f, 0xb2, ..] => return Err(unsupported("single-step across a stack segment load")),
            [0x8e, modrm, ..] if modrm & 0x38 == 0x10 => {
                return Err(unsupported("single-step across a stack segment load"));
            }
            [0x9c | 0x9d | 0xcf, ..] => {
                return Err(unsupported("single-step across a flags stack operation"));
            }
            [0xcc | 0xf1, ..] => {
                return Err(unsupported("single-step across a breakpoint instruction"));
            }
            [0xc7, 0xf8, ..] => return Err(unsupported("single-step across transaction entry")),
            [] | [0x0f | 0x8e | 0xc7] => {
                return Err(unsupported("single-step with an incomplete opcode"));
            }
            _ => {}
        }
        self.repeat = rep && matches!(bytes, [0x6c..=0x6f | 0xa4..=0xa7 | 0xaa..=0xaf, ..]);
        self.pc = pc;
        Ok(())
    }
}

fn unsupported(call: &'static str) -> Stop {
    Stop::Call(call, -i64::from(libc::ENOTSUP))
}

/// # Safety
/// The pointers are the kernel's SIGTRAP arguments. `session.old` is the saved disposition.
unsafe fn forward_trap(
    session: &Session,
    signum: libc::c_int,
    info: *mut libc::siginfo_t,
    frame: *mut libc::ucontext_t,
) {
    let old = &session.old;
    // SAFETY: `info` is live; Linux forces synchronous traps even under SIG_IGN.
    if old.sa_sigaction == libc::SIG_IGN && unsafe { (*info).si_code } <= 0 {
        return;
    }
    if matches!(old.sa_sigaction, libc::SIG_DFL | libc::SIG_IGN) {
        // Restore the default and queue the fatal signal to the same thread. It is delivered
        // once this handler returns (SIGTRAP is currently masked).
        // SAFETY: `sigaction` is async-signal-safe and the kernel validates the syscalls.
        unsafe {
            let mut default: libc::sigaction = mem::zeroed();
            default.sa_sigaction = libc::SIG_DFL;
            if libc::sigaction(signum, &raw const default, ptr::null_mut()) == 0 {
                let pid = syscall(libc::SYS_getpid, [0; 6]);
                let tid = syscall(libc::SYS_gettid, [0; 6]);
                if syscall(
                    libc::SYS_tgkill,
                    [pid as usize, tid as usize, signum as usize, 0, 0, 0],
                ) == 0
                {
                    return;
                }
            }
        }
        abort(b"x2: --steps: cannot forward SIGTRAP\n");
    }
    // Compensate for the wrapper's implicit SIGTRAP mask and, if capture just ended, its
    // temporary block of all other signals. Sigreturn restores the old handler's frame mask.
    // SAFETY: The kernel mask occupies the first aligned word of the signal frame's mask.
    let mut mask =
        unsafe { (&raw const (*frame).uc_sigmask).cast::<u64>().read() } | action_mask(old);
    if old.sa_flags & libc::SA_NODEFER == 0 {
        mask |= TRAP_MASK;
    }
    // SAFETY: The kernel reads one live mask word and does not retain the pointer.
    let masked = unsafe {
        syscall(
            libc::SYS_rt_sigprocmask,
            [
                libc::SIG_SETMASK as usize,
                (&raw const mask).addr(),
                0,
                8,
                0,
                0,
            ],
        )
    };
    if masked != 0 {
        abort(b"x2: --steps: cannot restore the old SIGTRAP handler's mask\n");
    }
    // SAFETY: `sa_flags` selects the ABI of the saved, non-default C signal handler.
    unsafe {
        if old.sa_flags & libc::SA_SIGINFO != 0 {
            let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                mem::transmute(old.sa_sigaction);
            handler(signum, info, frame.cast());
        } else {
            let handler: extern "C" fn(libc::c_int) = mem::transmute(old.sa_sigaction);
            handler(signum);
        }
    }
}

fn abort(message: &[u8]) -> ! {
    // SAFETY: `write` reads the supplied span. `_exit` terminates all threads on Linux.
    unsafe {
        syscall(
            libc::SYS_write,
            [
                libc::STDERR_FILENO as usize,
                message.as_ptr().addr(),
                message.len(),
                0,
                0,
                0,
            ],
        );
        libc::_exit(1);
    }
}

/// A syscall that does not touch the target's errno or resolve libc symbols from its handler.
///
/// # Safety
/// Arguments must meet the specified Linux x86-64 syscall's requirements.
unsafe fn syscall(number: libc::c_long, args: [usize; 6]) -> isize {
    let result;
    // SAFETY: The caller supplies syscall-specific arguments; the entry uses the x86-64 ABI.
    unsafe {
        asm!("syscall",
            inlateout("rax") number as isize => result, in("rdi") args[0], in("rsi") args[1],
            in("rdx") args[2], in("r10") args[3], in("r8") args[4], in("r9") args[5],
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}
