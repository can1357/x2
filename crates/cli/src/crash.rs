//! The crash handler: what `x2` does when a fatal signal ends it.
//!
//! [`install`] (the first thing `main` does) takes over `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`,
//! `SIGTRAP` and `SIGABRT` (a Rust panic aborts). On one of them the crashing thread writes a
//! report to stderr and two files into `$X2_CRASH_DIR` (default: the temporary directory):
//!
//! - **Report**: the signal and fault address (with the panic message for a Rust panic); the
//!   stack, innermost first, with Rust/C frames (demangled), JIT code (named by trace or
//!   baseline function) and the Python/JavaScript frames each driver activation runs placed
//!   where Rust entered the driver (`vm::frame::DriverFloors`); the registers; the machine code
//!   around the pc (the trace's listing notes and exit names for JIT code); the bytecode around
//!   the innermost guest frame's instruction (for JIT code: where its next exit resumes).
//! - **`x2-crash-PID.dmp`**: a minidump of every thread ([`minidump`]) with the JIT code and the
//!   value stacks, for `minidump-stackwalk` and `lldb`.
//! - **`x2-crash-PID.jit.pb`**: everything the JIT knows (`crash.proto`, [`jit_info`]): its
//!   regions with their machine code and disassembly, traces, exits, baseline functions, options
//!   and counters, with the fault and the stack above.
//!
//! The work runs on the crashing thread, on a stack of its own ([`STACK_BYTES`], reserved at
//! install), in `gc::scratch` (small allocations stay off malloc, whose lock the crash may
//! hold), in sections: a fault inside a section (a corrupt frame chain) is reported in one line
//! and the next section starts on a fresh crash stack, so the files are still written. A
//! watchdog `alarm` ends a report that hangs. Other threads that crash meanwhile wait for the
//! first. Afterwards the process ends with the same signal (a core file where enabled): a
//! memory fault returns to the faulting instruction with the default disposition, after the
//! handler that was installed before (Rust's stack-overflow report) had its turn.
//!
//! Signals another thread or process sent (`kill -SEGV`, `faulthandler._sigsegv()`) and the
//! deliberate crashes of `faulthandler` end the process without a report, as in CPython.
//! `faulthandler.enable()` replaces these handlers until `disable()`.
//! `X2_CRASH_HANDLER=0` leaves the signals alone.

mod context;
mod images;
mod jit_info;
mod memory;
mod minidump;
mod proto;
mod report;
mod stack;
mod unwind;

use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::fmt::Write as _;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, Ordering};
use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt as _;
use std::sync::OnceLock;
use std::{env, mem};

use vm::VmThread;

use context::Registers;
use report::Out;
use stack::Frame;

/// The signals the handler takes over, with their names.
const SIGNALS: [(c_int, &str); 6] = [
    (libc::SIGSEGV, "SIGSEGV"),
    (libc::SIGBUS, "SIGBUS"),
    (libc::SIGILL, "SIGILL"),
    (libc::SIGFPE, "SIGFPE"),
    (libc::SIGTRAP, "SIGTRAP"),
    (libc::SIGABRT, "SIGABRT"),
];

/// Bytes of the stack the report runs on (pages are touched only as used).
const STACK_BYTES: usize = 4 << 20;

/// Seconds a report may take before the watchdog's `SIGALRM` ends the process.
const WATCHDOG_SECONDS: u32 = 60;

/// Faults inside the report after which the handler gives up on it.
const MAX_NESTED_FAULTS: u32 = 8;

/// [`STATE`]: no crash yet.
const IDLE: u8 = 0;
/// [`STATE`]: the crashing thread runs the report sections.
const REPORTING: u8 = 1;
/// [`STATE`]: the report is done; the process is ending.
const FINISHING: u8 = 2;

/// Where the handler is.
static STATE: AtomicU8 = AtomicU8::new(IDLE);
/// The `pthread_t` of the crashing thread (0: none yet).
static CRASH_THREAD: AtomicU64 = AtomicU64::new(0);
/// The highest address of the crash stack (null before [`install`]).
static STACK_TOP: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());
/// The main interpreter's VM ([`attach`]): the JIT state and guest frames when the crashing
/// thread runs no VM.
static MAIN: AtomicPtr<VmThread> = AtomicPtr::new(ptr::null_mut());
/// Set once [`install`] ran.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// The dispositions [`install`] replaced, in [`SIGNALS`] order.
static PREVIOUS: [OnceLock<libc::sigaction>; SIGNALS.len()] = [const { OnceLock::new() }; 6];

/// What [`install`] fixed for the report.
struct Settings {
    /// The directory the files go to.
    dir: Vec<u8>,
    /// The command line.
    argv: Vec<String>,
    /// Whether stderr is a terminal that takes colors.
    color: bool,
}

/// Set by [`install`].
static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// A Rust panic's message and location, recorded by the panic hook before it aborts.
static PANIC: OnceLock<String> = OnceLock::new();

/// The crash being reported, owned by the crashing thread once it set [`STATE`].
struct Crash {
    /// The signal and where.
    fault: Fault,
    /// The signal's name.
    name: &'static str,
    /// The registers it interrupted.
    registers: Registers,
    /// The next section to run.
    section: usize,
    /// Faults inside sections so far.
    nested: u32,
    /// The last of them: its signal and address.
    last_nested: (c_int, u64),
    /// The VM the crashing thread runs, else the main one; null for none.
    vm: *mut VmThread,
    /// Whether `vm` is the crashing thread's own (its guest frames are the crash's).
    own_vm: bool,
    /// The crashing thread's native stack base (0: unknown).
    stack_base: u64,
    /// The JIT's state, once taken.
    jit: Option<jit::crash::Snapshot>,
    /// The stack, once walked.
    frames: Vec<Frame>,
    /// The minidump's and JIT record's paths, once written.
    files: Vec<(&'static str, String)>,
}

/// [`CRASH`]'s cell: written and read by the crashing thread only.
struct CrashCell(UnsafeCell<Option<Crash>>);

// SAFETY: only the thread that moved `STATE` out of `IDLE` touches the cell.
unsafe impl Sync for CrashCell {}

static CRASH: CrashCell = CrashCell(UnsafeCell::new(None));

/// The crash in progress.
///
/// # Safety
/// The calling thread is the crashing thread, and no other reference to it is live.
unsafe fn crash() -> &'static mut Crash {
    // SAFETY: caller contract; `first` filled the cell before any section runs.
    unsafe { (*CRASH.0.get()).as_mut().unwrap_unchecked() }
}

/// The signal that ended the process, as the handler received it.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    /// The signal number (`SIGSEGV`, ...).
    pub signal: i32,
    /// Its `si_code`.
    pub code: i32,
    /// Its `si_addr`: the faulting address of a memory fault (0 for other signals).
    pub address: u64,
    /// The crashing thread's native id (`threading.get_native_id()`; on Linux its tid).
    pub thread: u64,
}

/// Takes over the fatal signals (see the module docs); nothing when `X2_CRASH_HANDLER` is
/// `0` or `off`. `main` calls it before anything else runs.
pub fn install() {
    if env::var_os("X2_CRASH_HANDLER").is_some_and(|value| value == "0" || value == "off") {
        return;
    }
    if INSTALLED.swap(true, Ordering::Relaxed) {
        return;
    }
    let Ok(stack) = pal::memory::allocate_lazy_read_write(STACK_BYTES) else {
        return;
    };
    // The lowest page is a guard: a report that overflows its stack faults instead of
    // writing below it.
    // SAFETY: the page is the start of the fresh mapping, which nothing else uses.
    let _ = unsafe {
        pal::memory::protect(
            stack,
            pal::memory::page_size(),
            pal::memory::Access::Reserved,
        )
    };
    STACK_TOP.store(stack.as_ptr().wrapping_add(STACK_BYTES), Ordering::Release);
    #[cfg(target_os = "macos")]
    images::prepare();
    let dir = env::var_os("X2_CRASH_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(env::temp_dir, Into::into);
    let mut dir = dir.as_os_str().as_bytes().to_vec();
    while dir.len() > 1 && dir.last() == Some(&b'/') {
        dir.pop();
    }
    // SAFETY: `isatty` only inspects the descriptor.
    let color = unsafe { libc::isatty(2) } == 1 && env::var_os("NO_COLOR").is_none();
    let _ = SETTINGS.set(Settings {
        dir,
        argv: env::args_os()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        color,
    });
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = PANIC.set(info.to_string());
        previous_hook(info);
    }));
    for (index, &(signum, _)) in SIGNALS.iter().enumerate() {
        // SAFETY: plain C storage, fully initialised before it is installed; `sigaction`
        // replaces the disposition of a valid signal.
        unsafe {
            let mut ours: libc::sigaction = mem::zeroed();
            ours.sa_sigaction = handler as *const () as libc::sighandler_t;
            // `SA_NODEFER`: a fault inside the report is delivered (and skips its section)
            // instead of killing the process.
            ours.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
            libc::sigemptyset(&raw mut ours.sa_mask);
            let mut previous: libc::sigaction = mem::zeroed();
            if libc::sigaction(signum, &raw const ours, &raw mut previous) == 0 {
                let _ = PREVIOUS[index].set(previous);
            }
        }
    }
}

/// Records the main interpreter's VM: a crash on a thread that runs no Python or JavaScript
/// still reports its JIT state and guest frames. `main` calls [`detach`] before the VM drops.
pub fn attach(vm: &mut VmThread) {
    MAIN.store(vm, Ordering::Release);
}

/// Forgets the VM [`attach`] recorded.
pub fn detach() {
    MAIN.store(ptr::null_mut(), Ordering::Release);
}

/// The calling thread's `pthread_t` as a number.
fn thread_key() -> u64 {
    // SAFETY: `pthread_self` has no preconditions.
    unsafe { libc::pthread_self() as u64 }
}

/// The handler of every signal in [`SIGNALS`].
extern "C" fn handler(signum: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    // SAFETY: the kernel passes a valid `siginfo_t` and context to an `SA_SIGINFO` handler.
    let sent = unsafe { pal::signal::sent(info, context) };
    let me = thread_key();
    match STATE.compare_exchange(IDLE, REPORTING, Ordering::AcqRel, Ordering::Acquire) {
        // `abort()` sends `SIGABRT` too: a Rust panic, a C library's verdict.
        Ok(_) if (sent && signum != libc::SIGABRT) || pal::signal::crash_report_suppressed() => {
            terminate(signum);
        }
        Ok(_) => {
            CRASH_THREAD.store(me, Ordering::Release);
            // SAFETY: this thread won the crash; `info` and `context` are the kernel's.
            unsafe { first(signum, info, context, sent) };
        }
        Err(REPORTING) if CRASH_THREAD.load(Ordering::Acquire) == me => nested(signum, info),
        Err(_) if CRASH_THREAD.load(Ordering::Acquire) == me => terminate(signum),
        Err(_) => {
            // Another thread is reporting; it ends the process when done.
            for _ in 0..(WATCHDOG_SECONDS * 10) {
                // SAFETY: `usleep` has no memory-safety preconditions.
                unsafe { libc::usleep(100_000) };
            }
            terminate(signum);
        }
    }
}

/// The first fatal signal: records it, runs the report on the crash stack, then lets the
/// signal end the process.
///
/// # Safety
/// The calling thread owns the crash; `info` and `context` are the kernel's for this signal,
/// which was `sent` rather than raised by an instruction.
unsafe fn first(signum: c_int, info: *mut libc::siginfo_t, context: *mut c_void, sent: bool) {
    // SAFETY: `alarm` and `signal` are async-signal-safe; the watchdog's default action ends
    // a report that hangs (a lock the crash left held).
    unsafe {
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::alarm(WATCHDOG_SECONDS);
    }
    // SAFETY: caller contract.
    let (code, address) = unsafe { ((*info).si_code, fault_address(info)) };
    let name = SIGNALS
        .iter()
        .find(|&&(number, _)| number == signum)
        .map_or("signal", |&(_, name)| name);
    // SAFETY: caller contract.
    let registers = unsafe { Registers::from_ucontext(context) };
    let (vm, own_vm, stack_base) = crashing_vm();
    // SAFETY: the crashing thread owns the cell; nothing reads it before this write.
    unsafe {
        *CRASH.0.get() = Some(Crash {
            fault: Fault {
                signal: signum,
                code,
                address,
                thread: vm::threads::current_native_id(),
            },
            name,
            registers,
            section: 0,
            nested: 0,
            last_nested: (0, 0),
            vm,
            own_vm,
            stack_base,
            jit: None,
            frames: Vec::new(),
            files: Vec::new(),
        });
    }
    let top = STACK_TOP.load(Ordering::Acquire);
    if top.is_null() {
        terminate(signum);
    }
    // SAFETY: `top` is the end of the reserved crash stack, 16-byte aligned (page aligned).
    unsafe { on_stack(ptr::null_mut(), run_sections, top) };
    STATE.store(FINISHING, Ordering::Release);
    // SAFETY: caller contract.
    unsafe { chain(signum, info, context) };
    let refaults = !sent
        && (matches!(
            signum,
            libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGFPE
        ) || (signum == libc::SIGTRAP && cfg!(target_arch = "aarch64")));
    if refaults {
        // Back to the faulting instruction with the default disposition: the process ends
        // there, and a core file (where enabled) shows the fault itself.
        // SAFETY: `signal` is async-signal-safe.
        unsafe { libc::signal(signum, libc::SIG_DFL) };
        return;
    }
    terminate(signum);
}

/// `si_addr` of a signal.
///
/// # Safety
/// `info` is the kernel's `siginfo_t`.
unsafe fn fault_address(info: *const libc::siginfo_t) -> u64 {
    cfg_select! {
        target_vendor = "apple" => {
            // SAFETY: caller contract.
            unsafe { (*info).si_addr.addr() as u64 }
        }
        _ => {
            // SAFETY: caller contract; every signal the handler takes fills `si_addr`.
            unsafe { (*info).si_addr().addr() as u64 }
        }
    }
}

/// The VM the crashing thread runs, whether it is its own (else the main VM, or null), and the
/// thread's native stack base (0: unknown).
fn crashing_vm() -> (*mut VmThread, bool, u64) {
    let state = vm::gil::current_thread_state();
    if !state.is_null() {
        // SAFETY: a thread's current state is live while it runs it.
        unsafe {
            return (
                vm::threads::ThreadState::context(state),
                true,
                (*state).native_stack_base() as u64,
            );
        }
    }
    (MAIN.load(Ordering::Acquire), false, 0)
}

/// Calls the handler [`install`] replaced for `signum`, if it is a function (Rust's
/// stack-overflow handler reports a guard-page hit and aborts; for other faults it restores the
/// default and returns).
///
/// # Safety
/// `info` and `context` are the kernel's for this signal.
unsafe fn chain(signum: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let Some(previous) = SIGNALS
        .iter()
        .position(|&(number, _)| number == signum)
        .and_then(|index| PREVIOUS[index].get())
    else {
        return;
    };
    if previous.sa_sigaction == libc::SIG_DFL || previous.sa_sigaction == libc::SIG_IGN {
        return;
    }
    // SAFETY: restoring the disposition the process had before `install`.
    unsafe { libc::sigaction(signum, previous, ptr::null_mut()) };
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
        // SAFETY: another function disposition holds a one-argument handler.
        let handler = unsafe {
            mem::transmute::<libc::sighandler_t, extern "C" fn(c_int)>(previous.sa_sigaction)
        };
        handler(signum);
    }
}

/// Ends the process with `signum`'s default action (`_exit` should that return).
fn terminate(signum: c_int) -> ! {
    STATE.store(FINISHING, Ordering::Release);
    // SAFETY: async-signal-safe calls on plain C storage.
    unsafe {
        libc::signal(signum, libc::SIG_DFL);
        let mut set: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, signum);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, ptr::null_mut());
        libc::raise(signum);
        libc::_exit(128 + signum)
    }
}

/// A fault while the report runs (a corrupt chain it followed): notes it and goes on with the
/// next section on a fresh crash stack. The interrupted section's frames are abandoned.
fn nested(signum: c_int, info: *mut libc::siginfo_t) -> ! {
    // SAFETY: only the crashing thread gets here, and the section it interrupted no longer
    // runs.
    let crash = unsafe { crash() };
    crash.nested += 1;
    // SAFETY: the kernel's `siginfo_t`.
    crash.last_nested = (signum, unsafe { fault_address(info) });
    let top = STACK_TOP.load(Ordering::Acquire);
    // SAFETY: the crash stack's end; the frames on it belong to the abandoned section. The
    // signal frame lies on the small alternate stack: nothing more runs here.
    unsafe { on_stack(ptr::null_mut(), resume_sections, top) };
    terminate(crash.fault.signal)
}

/// Notes the nested fault, runs the remaining sections, then ends the process (the handler
/// frame the first signal entered may be gone).
extern "C" fn resume_sections(_: *mut c_void) {
    // SAFETY: the crashing thread; the section that faulted is abandoned.
    let crash = unsafe { crash() };
    let (signum, address) = crash.last_nested;
    let name = SIGNALS
        .iter()
        .find(|&&(number, _)| number == signum)
        .map_or("signal", |&(_, name)| name);
    let section = crash.section.saturating_sub(1);
    let mut out = Out::stderr();
    let _ = writeln!(
        out,
        "\n  [{name} at {address:#x} while writing the {}; skipped]",
        SECTIONS.get(section).map_or("report", |&(title, _)| title)
    );
    out.flush();
    // SAFETY: the section that may have been writing the minidump is abandoned: its threads
    // run again (a stopped one may hold a lock the next sections need).
    unsafe { minidump::release() };
    if crash.nested <= MAX_NESTED_FAULTS {
        run_sections(ptr::null_mut());
    }
    terminate(crash.fault.signal);
}

/// A report section: the title a fault inside it names, and its work.
type Section = (&'static str, fn(&mut Crash, &mut Out));

/// The report's sections in order.
const SECTIONS: [Section; 9] = [
    ("header", report::header),
    ("JIT state", take_jit),
    ("stack", report::stack),
    ("registers", report::registers),
    ("machine code", report::code),
    ("bytecode", report::bytecode),
    ("minidump", write_minidump),
    ("JIT record", write_record),
    ("footer", report::footer),
];

/// Runs the sections from the next one on (on the crash stack).
extern "C" fn run_sections(_: *mut c_void) {
    gc::scratch(|| {
        let mut out = Out::stderr();
        loop {
            // SAFETY: the crashing thread; each section gets the crash for its duration.
            let crash = unsafe { crash() };
            let Some(&(_, section)) = SECTIONS.get(crash.section) else {
                break;
            };
            crash.section += 1;
            section(crash, &mut out);
            out.flush();
        }
    });
}

/// Takes the JIT's state from the VM's engine.
fn take_jit(crash: &mut Crash, _: &mut Out) {
    let Some(vm) = NonNull::new(crash.vm) else {
        return;
    };
    // SAFETY: the VM is live (its thread crashed in it, or `attach` recorded it); the engine
    // is read as the crash left it.
    if let Some(engine) = unsafe { jit::Engine::of(vm.as_ref()) } {
        crash.jit = Some(jit::crash::Snapshot::take(engine));
    }
}

/// The settings [`install`] fixed.
fn settings() -> &'static Settings {
    SETTINGS
        .get()
        .expect("the handler runs only once installed")
}

/// `<dir>/x2-crash-<pid><suffix>`.
fn file_path(suffix: &str) -> String {
    let dir = String::from_utf8_lossy(&settings().dir);
    format!("{dir}/x2-crash-{}{suffix}", std::process::id())
}

/// Creates (or truncates) `path` for writing; the descriptor or the errno.
fn create(path: &str) -> Result<c_int, c_int> {
    let path = CString::new(OsStr::new(path).as_bytes()).map_err(|_| libc::EINVAL)?;
    // SAFETY: a NUL-terminated path; `open` is async-signal-safe.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o644,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        Ok(fd)
    }
}

/// Writes the minidump.
fn write_minidump(crash: &mut Crash, out: &mut Out) {
    let path = file_path(".dmp");
    let fd = match create(&path) {
        Ok(fd) => fd,
        Err(errno) => {
            report::file_failed(out, "minidump", &path, errno);
            return;
        }
    };
    let mut memory = Vec::new();
    if let Some(jit) = &crash.jit {
        memory.extend(jit.regions.iter().map(|region| (region.start, region.len)));
    }
    if let Some(vm) = NonNull::new(crash.vm) {
        // SAFETY: a live VM's thread fields, read as the crash left them.
        let th = unsafe { &raw const (*vm.as_ptr()).rt.th };
        // SAFETY: as above.
        let (start, high) = unsafe { ((*th).stack_start.addr(), (*th).high_water.addr()) };
        if start < high {
            memory.push((start as u64, (high - start) as u64));
        }
    }
    let result = minidump::write(
        fd,
        &minidump::Dump {
            fault: &crash.fault,
            registers: &crash.registers,
            memory: &memory,
        },
    );
    // SAFETY: the descriptor `create` opened.
    unsafe { libc::close(fd) };
    match result {
        Ok(_) => crash.files.push(("minidump", path)),
        Err(errno) => report::file_failed(out, "minidump", &path, errno),
    }
}

/// Writes the JIT record (`crash.proto`).
fn write_record(crash: &mut Crash, out: &mut Out) {
    let path = file_path(".jit.pb");
    let mut record = proto::Writer::new();
    report::encode_crash(crash, &mut record);
    if let Some(jit) = &crash.jit {
        record.message(4, |w| jit_info::encode(jit, w));
    }
    let bytes = record.into_bytes();
    let result = create(&path).and_then(|fd| {
        let written = report::write_all(fd, &bytes);
        // SAFETY: the descriptor `create` opened.
        unsafe { libc::close(fd) };
        written
    });
    match result {
        Ok(()) => crash.files.push(("JIT record", path)),
        Err(errno) => report::file_failed(out, "JIT record", &path, errno),
    }
}

/// Calls `entry(arg)` with the stack pointer at `top`, then returns on the caller's stack.
///
/// # Safety
/// `top` is the 16-byte aligned end of a writable stack that nothing else uses.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn on_stack(arg: *mut c_void, entry: extern "C" fn(*mut c_void), top: *mut u8) {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "mov x9, sp",
        "mov sp, x2",
        "sub sp, sp, #16",
        "str x9, [sp]",
        "blr x1",
        "ldr x9, [sp]",
        "mov sp, x9",
        "ldp x29, x30, [sp], #16",
        "ret",
    )
}

/// Calls `entry(arg)` with the stack pointer at `top`, then returns on the caller's stack.
///
/// # Safety
/// `top` is the 16-byte aligned end of a writable stack that nothing else uses.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn on_stack(arg: *mut c_void, entry: extern "C" fn(*mut c_void), top: *mut u8) {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "mov rsp, rdx",
        "call rsi",
        "mov rsp, rbp",
        "pop rbp",
        "ret",
    )
}
