//! CPython 3.15.2 signal semantics, with bounded waits and isolated POSIX state.
//!
//! By-design counts (not wall-time measurements): 4 tiny non-stress matrix VMs;
//! 1 non-stress stdlib-import VM; 2 non-stress native/owner-check VMs; 1 non-stress
//! teardown VM; 1 non-stress blocking-test child VM; 1 minimal native-only stress VM.
//! Only the matrix smoke uses both drivers/step-reentry. Blocking coverage runs in
//! a child with an 8-second hard deadline; all other descriptor reads are nonblocking.

mod support;

use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use abi::{Thread, Value};
use objects::dict::Dict;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, call as object_call, descr, dict,
    intern, list, tuple,
};
use vm::{VmThread, call, function};

static PROCESS_SIGNALS: Mutex<()> = Mutex::new(());
const CHILD_MARKER: &str = "X2_SIGNAL_BLOCKING_CHILD";
const BLOCKING_TEST: &str = "blocking_waits_are_thread_directed_and_have_a_hard_deadline";
const SENT_SEGV_MARKER: &str = "X2_SIGNAL_SENT_SEGV_CHILD";
const SENT_SEGV_TEST: &str = "a_sent_sigsegv_ends_the_process_with_the_default_action";

fn empty_mask() -> libc::sigset_t {
    // SAFETY: sigemptyset initialises this correctly sized, writable C storage.
    let mut mask: libc::sigset_t = unsafe { mem::zeroed() };
    // SAFETY: mask is writable and properly aligned.
    assert_eq!(unsafe { libc::sigemptyset(&raw mut mask) }, 0);
    mask
}

fn query_action(number: i32) -> libc::sigaction {
    // SAFETY: sigaction is plain C storage, filled by the query below.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: a null new action queries the disposition into writable storage.
    assert_eq!(
        // SAFETY: action is live writable sigaction storage; a null action queries the disposition.
        unsafe { libc::sigaction(number, std::ptr::null(), &raw mut action) },
        0
    );
    action
}

fn set_disposition(number: i32, handler: libc::sighandler_t) {
    // SAFETY: zero is valid C storage; the mask is explicitly initialised below.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handler;
    action.sa_mask = empty_mask();
    // SAFETY: action is initialised and number is one of the controlled test signals.
    assert_eq!(
        // SAFETY: action is fully initialized and remains live for this call.
        unsafe { libc::sigaction(number, &raw const action, std::ptr::null_mut()) },
        0
    );
}

#[cfg(target_os = "macos")]
const fn last_signal() -> i32 {
    31
}

#[cfg(target_os = "linux")]
fn last_signal() -> i32 {
    libc::SIGRTMAX()
}

/// Holds the process lock and restores the harness thread's exact incoming state.
struct SignalEnvironment {
    _lock: MutexGuard<'static, ()>,
    mask: libc::sigset_t,
    actions: Vec<(i32, libc::sigaction)>,
    timers: [libc::itimerval; 3],
    controlled: Vec<i32>,
}

impl SignalEnvironment {
    fn new() -> Self {
        let lock = PROCESS_SIGNALS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut mask = empty_mask();
        // SAFETY: a null new mask queries this harness worker's original mask.
        assert_eq!(
            // SAFETY: mask is live writable sigset_t storage; a null input queries the mask.
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut mask) },
            0
        );
        let mut actions = Vec::with_capacity(last_signal() as usize);
        for number in 1..=last_signal() {
            // SAFETY: zero is valid storage before sigaction fills it.
            let mut action: libc::sigaction = unsafe { mem::zeroed() };
            // SAFETY: the query validates platform-reserved signal numbers itself.
            if unsafe { libc::sigaction(number, std::ptr::null(), &raw mut action) } == 0 {
                actions.push((number, action));
            }
        }
        // SAFETY: itimerval is plain integer C storage, filled by getitimer.
        let mut timers: [libc::itimerval; 3] = unsafe { mem::zeroed() };
        for (which, timer) in timers.iter_mut().enumerate() {
            // SAFETY: these are the three valid timer selectors and writable records.
            assert_eq!(unsafe { libc::getitimer(which as i32, timer) }, 0);
        }
        let mut controlled = Vec::with_capacity(5);
        controlled.extend([libc::SIGINT, libc::SIGUSR1, libc::SIGUSR2, libc::SIGALRM]);
        #[cfg(target_os = "linux")]
        controlled.push(libc::SIGRTMAX());
        let environment = Self {
            _lock: lock,
            mask,
            actions,
            timers,
            controlled,
        };
        environment.disarm();
        let mut test_mask = empty_mask();
        for &number in &environment.controlled {
            // SAFETY: every controlled number is a valid, catchable platform signal.
            assert_eq!(unsafe { libc::sigaddset(&raw mut test_mask, number) }, 0);
        }
        // Clearing pending controlled signals by ignoring them precedes unblocking.
        // SAFETY: test_mask is initialised; only this harness thread's mask changes.
        assert_eq!(
            // SAFETY: test_mask is a live initialized sigset_t owned by this frame.
            unsafe {
                libc::pthread_sigmask(
                    libc::SIG_UNBLOCK,
                    &raw const test_mask,
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // Make startup SIGINT coverage deterministic even if cargo inherited SIG_IGN.
        set_disposition(libc::SIGINT, libc::SIG_DFL);
        environment
    }

    fn disarm(&self) {
        let disabled = libc::itimerval {
            it_interval: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            it_value: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
        };
        for which in 0..3 {
            // SAFETY: disabling a valid process timer requires no live Python state.
            unsafe { libc::setitimer(which, &raw const disabled, std::ptr::null_mut()) };
        }
        for &number in &self.controlled {
            // SIG_IGN discards pending signals, including a directed watchdog pulse.
            set_disposition(number, libc::SIG_IGN);
        }
    }
}

impl Drop for SignalEnvironment {
    fn drop(&mut self) {
        self.disarm();
        for (number, action) in &self.actions {
            // SAFETY: action is the exact original record read from this signal.
            unsafe { libc::sigaction(*number, action, std::ptr::null_mut()) };
        }
        // SAFETY: restore the original mask of this same harness worker thread.
        unsafe {
            libc::pthread_sigmask(
                libc::SIG_SETMASK,
                &raw const self.mask,
                std::ptr::null_mut(),
            )
        };
        for (which, timer) in self.timers.iter().enumerate() {
            // SAFETY: original process timers are restored after original dispositions.
            unsafe { libc::setitimer(which as i32, timer, std::ptr::null_mut()) };
        }
    }
}

struct SignalInterpreter {
    vm: Option<Box<vm::Interpreter>>,
    environment: SignalEnvironment,
}

impl SignalInterpreter {
    fn main_context_mut(&mut self) -> &mut VmThread {
        self.vm
            .as_deref_mut()
            .expect("live interpreter")
            .main_context_mut()
    }
}

impl Drop for SignalInterpreter {
    fn drop(&mut self) {
        // Discard pending test signals BEFORE VM cleanup restores/unblocks masks.
        self.environment.disarm();
        if let Some(mut interp) = self.vm.take() {
            interp.main_context_mut().run_exit_hooks();
            drop(interp);
        }
        // The environment field then restores all original dispositions and the mask.
    }
}

fn bare_interpreter(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    if builtins::install(vm).is_err() {
        let exception = vm.rt.take_exception();
        vm.run_exit_hooks();
        let _ = vm.rt.raise_value(exception);
        python_failure(vm);
    }
    interp
}

fn interpreter(config: vm::VmConfig) -> SignalInterpreter {
    let environment = SignalEnvironment::new();
    let vm = bare_interpreter(config);
    SignalInterpreter {
        vm: Some(vm),
        environment,
    }
}

fn normal_config() -> vm::VmConfig {
    support::config(vm::Driver::Match, false, false)
}

fn python_failure(vm: &mut VmThread) -> ! {
    let exception = vm.rt.take_exception();
    let description = support::describe(vm, exception);
    let traceback = vm::traceback::format_exception(vm, exception);
    panic!("Python exception: {description}\n{traceback}");
}

fn current_thread() -> usize {
    // SAFETY: pthread_self is valid for every executing native thread.
    let thread = unsafe { libc::pthread_self() };
    thread as usize
}

fn run(vm: &mut VmThread, source: &str) -> Value {
    let unit = support::compile(vm, source, "<signal test>");
    let code = vm.load_code(&unit).unwrap_or_else(|_| python_failure(vm));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    for (name, value) in [
        (
            "__name__",
            intern::intern_static(&mut vm.rt, "__main__").expect("module name"),
        ),
        (
            "thread_id",
            objects::int::from_i128(&mut vm.rt, current_thread() as i128).expect("thread id"),
        ),
    ] {
        let key = intern::intern_static(&mut vm.rt, name).expect("key");
        dict::setitem(&mut vm.rt, namespace, key, value).expect("binding");
    }
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals).unwrap_or_else(|_| python_failure(vm));
    globals
}

fn value(vm: &mut VmThread, globals: Value, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::exact(globals).expect("globals"),
        key,
    )
    .expect("value")
}

fn method(vm: &mut VmThread, module: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    let callable = attribute::getattr(&mut vm.rt, module, key)?;
    object_call::call(&mut vm.rt, callable, args, Value::NONE)
}

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [-1; 2];
    // SAFETY: pipe writes exactly two fresh descriptors into the array.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: each fresh descriptor is transferred to exactly one OwnedFd.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn nonblocking(fd: &OwnedFd) {
    // SAFETY: F_GETFL validates the live descriptor and has no pointer arguments.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0);
    // SAFETY: F_SETFL receives an integer mask and preserves all other file flags.
    assert_eq!(
        // SAFETY: fd is live and F_SETFL takes an integer flags argument.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
}

#[test]
fn small_signal_smoke_is_the_only_driver_matrix() {
    for (driver, reenter) in support::MODES {
        let mut interp = interpreter(support::config(driver, reenter, false));
        let vm = interp.main_context_mut();
        builtins::stdlib::signal::interrupt_main(vm, libc::SIGINT).expect("startup interrupt");
        assert_ne!(
            vm.rt.thread().pending_poll() & Thread::POLL_SIGNAL,
            0,
            "startup interrupt did not target this interpreter's poll word"
        );
        assert!(
            vm.service_poll().is_err(),
            "startup SIGINT handler did not propagate KeyboardInterrupt"
        );
        assert!(vm.rt.catch(Exc::KeyboardInterrupt));
        run(
            vm,
            "\
import _signal as s
seen = []
s.signal(s.SIGUSR1, lambda n, f: seen.append(n))
s.pthread_kill(thread_id, s.SIGUSR1)
assert seen == [s.SIGUSR1]
",
        );
    }
}

#[test]
fn stdlib_wrapper_and_exact_platform_surface_without_gc_stress() {
    let mut interp = interpreter(normal_config());
    let vm = interp.main_context_mut();
    run(vm, "\
import _signal as s
import sys
darwin = sys.platform == 'darwin'
expected = 'ITIMER_PROF ITIMER_REAL ITIMER_VIRTUAL ItimerError NSIG SIGABRT SIGALRM SIGBUS SIGCHLD SIGCONT SIGFPE SIGHUP SIGILL SIGINT SIGIO SIGIOT SIGKILL SIGPIPE SIGPROF SIGQUIT SIGSEGV SIGSTOP SIGSYS SIGTERM SIGTRAP SIGTSTP SIGTTIN SIGTTOU SIGURG SIGUSR1 SIGUSR2 SIGVTALRM SIGWINCH SIGXCPU SIGXFSZ SIG_BLOCK SIG_DFL SIG_IGN SIG_SETMASK SIG_UNBLOCK __doc__ __loader__ __name__ __package__ __spec__ alarm default_int_handler getitimer getsignal pause pthread_kill pthread_sigmask raise_signal set_wakeup_fd setitimer siginterrupt signal sigpending sigwait strsignal valid_signals'.split()
extra = 'SIGEMT SIGINFO' if darwin else 'SIGCLD SIGPOLL SIGPWR SIGRTMAX SIGRTMIN SIGSTKFLT pidfd_send_signal sigtimedwait sigwaitinfo struct_siginfo'
assert sorted(vars(s)) == sorted(expected + extra.split()), ('exports', sorted(vars(s)), sorted(expected + extra.split()))
assert s.NSIG == (32 if darwin else 65), ('NSIG', s.NSIG)
valid = set(range(1, 32)) if darwin else set(range(1, 32)) | set(range(34, 65))
assert s.valid_signals() == valid, ('valid signals', s.valid_signals(), valid)
assert s.SIGIOT == s.SIGABRT == 6, ('SIGIOT/SIGABRT', s.SIGIOT, s.SIGABRT)
assert (s.SIGUSR1, s.SIGUSR2) == ((30, 31) if darwin else (10, 12)), ('user signals', s.SIGUSR1, s.SIGUSR2)
assert (s.SIG_BLOCK, s.SIG_UNBLOCK, s.SIG_SETMASK) == ((1, 2, 3) if darwin else (0, 1, 2)), ('mask constants', s.SIG_BLOCK, s.SIG_UNBLOCK, s.SIG_SETMASK)
assert s.strsignal(s.SIGINT) == ('Interrupt: 2' if darwin else 'Interrupt'), ('SIGINT description', s.strsignal(s.SIGINT))
assert s.strsignal(s.SIGALRM) == ('Alarm clock: 14' if darwin else 'Alarm clock'), ('SIGALRM description', s.strsignal(s.SIGALRM))
assert s.ItimerError.__module__ == 'signal', ('ItimerError module', s.ItimerError.__module__)
assert issubclass(s.ItimerError, OSError), ('ItimerError base', s.ItimerError.__bases__)
assert s.getsignal(s.SIGINT) is s.default_int_handler, ('native SIGINT disposition', s.getsignal(s.SIGINT))
import signal
assert signal.Signals.SIGINT == s.SIGINT, ('wrapped SIGINT', signal.Signals.SIGINT, s.SIGINT)
assert signal.getsignal(signal.SIGINT) is s.default_int_handler, ('wrapped SIGINT disposition', signal.getsignal(signal.SIGINT))
assert signal.valid_signals() == s.valid_signals(), ('wrapped valid signals', signal.valid_signals(), s.valid_signals())
");
}

#[test]
fn native_protocols_errors_timers_wakeup_and_owner_isolation_share_one_vm() {
    let mut interp = interpreter(normal_config());
    let vm = interp.main_context_mut();
    let globals = run(vm, "\
import _signal as s
import sys
for handler in (False, True, 0.0, 1.0, None, 2):
    try: s.signal(s.SIGUSR1, handler)
    except TypeError as e:
        assert str(e) == 'signal handler must be signal.SIG_IGN, signal.SIG_DFL, or a callable object'
    else: raise AssertionError(handler)
class IntSubclass(int): pass
try: s.signal(s.SIGUSR1, IntSubclass(1))
except TypeError: pass
else: raise AssertionError('native sentinels require exact int')
try: s.signal(0, None)
except ValueError as e: assert str(e) == 'signal number out of range'
for f in (s.getsignal, s.strsignal):
    for n in (0, -1, s.NSIG):
        try: f(n)
        except ValueError as e: assert str(e) == 'signal number out of range'
        else: raise AssertionError('invalid signal accepted')
    try: f(1.0)
    except TypeError as e: assert str(e) == \"'float' object cannot be interpreted as an integer\"
    try: f(2**100)
    except OverflowError as e: assert str(e) == 'Python int too large to convert to C int'
try: s.signal(s.SIGKILL, s.SIG_IGN)
except OSError as e: assert e.errno == 22
try: s.default_int_handler(s.SIGINT, None)
except KeyboardInterrupt: pass
else: raise AssertionError('default handler must raise')
try: s.raise_signal(-1)
except OSError as e: assert e.args == (22, 'Invalid argument')
assert s.raise_signal(0) is None
events = []
def handler(n, frame): events.append((n, frame.f_code.co_name))
s.signal(s.SIGUSR1, handler)
s.pthread_kill(thread_id, s.SIGUSR1)
assert events == [(s.SIGUSR1, '<module>')]
assert s.signal(s.SIGUSR1, s.SIG_IGN) is handler
s.raise_signal(s.SIGUSR1)
assert len(events) == 1
for invalid in ([0], [s.NSIG], [2**100]):
    try: s.pthread_sigmask(s.SIG_BLOCK, invalid)
    except ValueError as e:
        bad = -1 if invalid[0] == 2**100 else invalid[0]
        assert str(e) == f'signal number {bad} out of range [1; {s.NSIG - 1}]'
    else: raise AssertionError('invalid mask accepted')
try: s.pthread_sigmask(9, [])
except OSError as e: assert e.args == (22, 'Invalid argument')
try: s.pthread_kill(0, 0)
except ProcessLookupError as e: assert e.errno == 3
assert s.getitimer(s.ITIMER_REAL) == (0.0, 0.0)
assert s.setitimer(s.ITIMER_REAL, -1e-10) == (0.0, 0.0)
# A disarmed timer keeps its interval on macOS; Linux reports none.
linux = sys.platform == 'linux'
s.setitimer(s.ITIMER_REAL, 0, 1e-10)
assert s.getitimer(s.ITIMER_REAL) == (0.0, 0.0 if linux else 1e-6)
s.setitimer(s.ITIMER_REAL, 0, 1.0000001)
assert s.getitimer(s.ITIMER_REAL) == (0.0, 0.0 if linux else 1.000001)
# An armed timer reports its rounded interval on both platforms.
s.setitimer(s.ITIMER_REAL, 3600, 1e-10)
assert s.getitimer(s.ITIMER_REAL)[1] == 1e-6
s.setitimer(s.ITIMER_REAL, 3600, 1.0000001)
assert s.getitimer(s.ITIMER_REAL)[1] == 1.000001
s.setitimer(s.ITIMER_REAL, 0)
for which in (-1, 3):
    try: s.getitimer(which)
    except s.ItimerError as e: assert e.args == (22, 'Invalid argument')
try: s.setitimer(s.ITIMER_REAL, -1)
except s.ItimerError as e: assert e.args == (22, 'Invalid argument')
for seconds, message in ((float('nan'), 'Invalid value NaN (not a number)'), (float('inf'), 'timestamp out of range for C PyTime_t'), (2**100, 'timestamp out of range for C PyTime_t'), ('x', 'must be real number, not str')):
    try: s.setitimer(s.ITIMER_REAL, seconds)
    except (ValueError, OverflowError, TypeError) as e: assert str(e) == message
    else: raise AssertionError(message)
class FloatOnly:
    def __float__(self): return 0.0
assert s.setitimer(0, FloatOnly()) == (0.0, 0.0)
assert s.alarm(3) == 0
assert s.alarm(0) == 3
try: s.set_wakeup_fd(-2)
except OSError as e: assert e.args == (9, 'Bad file descriptor')
try: s.set_wakeup_fd()
except TypeError as e: assert str(e) == 'set_wakeup_fd() takes exactly 1 positional argument (0 given)'
try: s.set_wakeup_fd(-1, spam=1)
except TypeError as e: assert str(e) == \"set_wakeup_fd() got an unexpected keyword argument 'spam'\"
errors = []
sys.unraisablehook = lambda e: errors.append((e.exc_value.errno, e.err_msg, e.object))
s.signal(s.SIGUSR1, lambda *args: None)
");
    let module = value(vm, globals, "s");
    let (reader, writer) = pipe();
    let fd = support::int(i64::from(writer.as_raw_fd()));
    assert!(method(vm, module, "set_wakeup_fd", &[fd]).is_err());
    assert_eq!(
        support::describe_pending(vm),
        format!(
            "ValueError: the fd {} must be in non-blocking mode",
            writer.as_raw_fd()
        )
    );
    nonblocking(&writer);
    nonblocking(&reader);
    assert_eq!(
        method(vm, module, "set_wakeup_fd", &[fd]),
        Ok(support::int(-1))
    );
    let thread_id =
        objects::int::from_i128(&mut vm.rt, current_thread() as i128).expect("thread id");
    assert_eq!(
        method(
            vm,
            module,
            "pthread_kill",
            &[thread_id, support::int(i64::from(libc::SIGUSR1))]
        ),
        Ok(Value::NONE)
    );
    let mut byte = 0_u8;
    // SAFETY: this nonblocking descriptor and one-byte buffer are live.
    assert_eq!(
        // SAFETY: reader is live and byte is writable for the requested single byte.
        unsafe { libc::read(reader.as_raw_fd(), (&raw mut byte).cast(), 1) },
        1
    );
    assert_eq!(byte, libc::SIGUSR1 as u8);
    drop(writer);
    assert_eq!(
        method(
            vm,
            module,
            "raise_signal",
            &[support::int(i64::from(libc::SIGUSR1))]
        ),
        Ok(Value::NONE)
    );
    assert_eq!(
        method(vm, module, "set_wakeup_fd", &[support::int(-1)]),
        Ok(fd)
    );
    let errors = value(vm, globals, "errors");
    assert_eq!(
        support::repr_of(vm, errors),
        "[(9, 'Exception ignored while trying to write to the signal wakeup fd', None)]"
    );

    // Two live interpreters are intentional here: this is the ownership boundary,
    // not a fresh interpreter for each assertion. The owner holds the only OS guard.
    support::deep(|| {
        let mut interp = bare_interpreter(normal_config());
        let other = interp.main_context_mut();
        let other_globals = run(other, "import _signal as s\n");
        let other_module = value(other, other_globals, "s");
        assert!(
            method(
                other,
                other_module,
                "signal",
                &[support::int(i64::from(libc::SIGUSR1)), support::int(1)]
            )
            .is_err()
        );
        assert_eq!(
            support::describe_pending(other),
            "ValueError: signal only works in main thread of the main interpreter"
        );
        assert!(method(other, other_module, "set_wakeup_fd", &[support::int(-1)]).is_err());
        assert_eq!(
            support::describe_pending(other),
            "ValueError: set_wakeup_fd only works in main thread of the main interpreter"
        );
        other.run_exit_hooks();
    });
}

static ROOTING_HANDLER: MethodDef = MethodDef::method(
    "handler",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: rooting_handler,
    },
);
fn rooting_handler(rt: &mut Rt, events: Value, args: &[Value]) -> PyResult<Value> {
    list::append(
        rt,
        Gc::<list::List>::exact(events).expect("events list"),
        args[0],
    )?;
    Ok(Value::NONE)
}
static FAILING_HANDLER: MethodDef = MethodDef::method(
    "bad",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: failing_handler,
    },
);
fn failing_handler(rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "handler failed"))
}

#[test]
fn small_native_only_rooting_case_is_the_only_gc_stress_vm() {
    let environment = SignalEnvironment::new();
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    let modules = dict::new(&mut vm.rt).expect("modules");
    vm.set_modules(modules);
    vm::modules::install(vm).expect("module attributes");
    let mut owner = SignalInterpreter {
        vm: Some(interp),
        environment,
    };
    let vm = owner.main_context_mut();
    let module = builtins::stdlib::signal::init(vm).unwrap_or_else(|_| python_failure(vm));
    let events = list::from_slice(&mut vm.rt, &[]).expect("events");
    let handler =
        descr::new_native_function(&mut vm.rt, &ROOTING_HANDLER, events).expect("handler");
    let bad =
        descr::new_native_function(&mut vm.rt, &FAILING_HANDLER, Value::NONE).expect("bad handler");
    let first = support::int(i64::from(libc::SIGUSR1));
    let second = support::int(i64::from(libc::SIGUSR2));
    assert!(method(vm, module, "signal", &[first, bad]).is_ok());
    assert!(method(vm, module, "signal", &[second, handler]).is_ok());
    vm.rt.collect();
    assert_eq!(method(vm, module, "getsignal", &[second]), Ok(handler));
    builtins::stdlib::signal::interrupt_main(vm, libc::SIGUSR1).expect("bad pending");
    builtins::stdlib::signal::interrupt_main(vm, libc::SIGUSR2).expect("good pending");
    builtins::stdlib::signal::interrupt_main(vm, libc::SIGUSR2).expect("coalesced pending");
    assert!(vm.service_poll().is_err());
    assert_eq!(support::describe_pending(vm), "ValueError: handler failed");
    assert_ne!(vm.rt.thread().pending_poll() & Thread::POLL_SIGNAL, 0);
    vm.service_poll().expect("remaining handler");
    assert_eq!(support::repr_of(vm, events), format!("[{}]", libc::SIGUSR2));
    let mask = tuple::from_slice(&mut vm.rt, &[first]).expect("signal mask");
    let block = support::int(i64::from(libc::SIG_BLOCK));
    let replace = support::int(i64::from(libc::SIG_SETMASK));
    let old = method(vm, module, "pthread_sigmask", &[block, mask]).expect("block mask");
    vm.rt.collect();
    assert!(method(vm, module, "pthread_sigmask", &[replace, old]).is_ok());
    assert_eq!(
        method(vm, module, "getitimer", &[support::int(0)]).map(|v| support::repr_of(vm, v)),
        Ok("(0.0, 0.0)".to_owned())
    );
    assert!(builtins::stdlib::signal::interrupt_main(vm, 0).is_err());
    assert_eq!(
        support::describe_pending(vm),
        "ValueError: signal number out of range"
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Once,
    UntilStopped,
}

/// Repeats thread-directed signals until stopped, never touching the interpreter.
struct SignalSender {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
    expired: Arc<AtomicBool>,
    error: Arc<AtomicI32>,
}

impl SignalSender {
    fn start(target: usize, number: i32, first_delay: Duration, delivery: Delivery) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_thread = Arc::clone(&stop);
        let expired = Arc::new(AtomicBool::new(false));
        let error = Arc::new(AtomicI32::new(0));
        let expired_thread = expired.clone();
        let error_thread = error.clone();
        let handle = thread::spawn(move || {
            let started = Instant::now();
            let mut delay = first_delay;
            loop {
                let (lock, ready) = &*stop_thread;
                let stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
                let (stopped, _) = ready
                    .wait_timeout_while(stopped, delay, |stopped| !*stopped)
                    .unwrap_or_else(PoisonError::into_inner);
                if *stopped {
                    break;
                }
                drop(stopped);
                if started.elapsed() >= Duration::from_secs(3) {
                    expired_thread.store(true, Ordering::Relaxed);
                }
                // SAFETY: target is the still-live harness worker running this
                // test; the sender is joined before that worker can leave the scope.
                let result = unsafe { libc::pthread_kill(target as libc::pthread_t, number) };
                if result != 0 {
                    error_thread.store(result, Ordering::Relaxed);
                    break;
                }
                if delivery == Delivery::Once {
                    break;
                }
                delay = Duration::from_millis(5);
            }
        });
        Self {
            stop,
            handle: Some(handle),
            expired,
            error,
        }
    }

    fn stop(&mut self) {
        let (lock, ready) = &*self.stop;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        ready.notify_one();
        if let Some(handle) = self.handle.take() {
            handle.join().expect("signal sender panicked");
        }
    }

    fn finish(mut self) {
        self.stop();
        assert_eq!(
            self.error.load(Ordering::Relaxed),
            0,
            "thread-directed signal delivery failed"
        );
        assert!(
            !self.expired.load(Ordering::Relaxed),
            "blocking signal operation exceeded its 3-second deadline"
        );
    }
}

impl Drop for SignalSender {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
fn blocking_waits_are_thread_directed_and_have_a_hard_deadline() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        blocking_child();
        return;
    }
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", BLOCKING_TEST, "--nocapture"])
        .env(CHILD_MARKER, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bounded signal test");
    let started = Instant::now();
    let mut timed_out = false;
    loop {
        if child.try_wait().expect("query child status").is_some() {
            break;
        }
        if started.elapsed() >= Duration::from_secs(8) {
            timed_out = true;
            child.kill().expect("kill hung signal test");
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = child
        .wait_with_output()
        .expect("collect signal test output");
    assert!(
        !timed_out && output.status.success(),
        "bounded signal child failed with {} (8-second deadline exceeded: {timed_out}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// CPython has no `SIGSEGV` handler, so a `kill()`-sent `SIGSEGV` ends it; Rust's
/// stack-overflow handler would swallow it (it only re-arms the default action and returns).
#[test]
fn a_sent_sigsegv_ends_the_process_with_the_default_action() {
    if std::env::var_os(SENT_SEGV_MARKER).is_some() {
        let mut interp = interpreter(normal_config());
        let vm = interp.main_context_mut();
        run(
            vm,
            "import _signal as s\nassert s.getsignal(s.SIGSEGV) == s.SIG_DFL\n",
        );
        // SAFETY: signalling this process; the default action ends it.
        unsafe { libc::kill(libc::getpid(), libc::SIGSEGV) };
        println!("survived");
        return;
    }
    let output = Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", SENT_SEGV_TEST, "--nocapture"])
        .env(SENT_SEGV_MARKER, "1")
        .output()
        .expect("run the SIGSEGV child");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&output.status),
        Some(libc::SIGSEGV),
        "child ended with {}:\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The `si_code` this kernel reports for a native `pthread_kill` of the calling thread.
/// Upstream Linux reports `SI_TKILL` (-6); some kernels, such as the 7.3 build box, report
/// `SI_USER` (0). CPython passes the kernel's value through unchanged.
#[cfg(target_os = "linux")]
fn native_thread_kill_code(number: i32) -> i32 {
    let mut mask = empty_mask();
    // SAFETY: mask is initialised and number is a valid catchable signal.
    assert_eq!(unsafe { libc::sigaddset(&raw mut mask, number) }, 0);
    let mut old = empty_mask();
    assert_eq!(
        // SAFETY: both sets are live; only this thread's mask changes, restored below.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const mask, &raw mut old) },
        0
    );
    assert_eq!(
        // SAFETY: the calling thread is live; the blocked signal stays pending (blocked
        // signals are queued even while ignored) until sigwaitinfo consumes it.
        unsafe { libc::pthread_kill(libc::pthread_self(), number) },
        0
    );
    // SAFETY: siginfo_t is plain C storage filled by sigwaitinfo.
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
    assert_eq!(
        // SAFETY: mask and info are live; the signal is pending, so this returns at once.
        unsafe { libc::sigwaitinfo(&raw const mask, &raw mut info) },
        number
    );
    assert_eq!(
        // SAFETY: old is this thread's mask saved by the SIG_BLOCK call above.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const old, std::ptr::null_mut()) },
        0
    );
    info.si_code
}

fn blocking_child() {
    let mut interp = interpreter(normal_config());
    let vm = interp.main_context_mut();
    // The explicit pending signal is directed at this worker. A delayed second
    // pulse bounds a broken sigwait; the parent process is the final hard timeout.
    let sender = SignalSender::start(
        current_thread(),
        libc::SIGUSR1,
        Duration::from_secs(3),
        Delivery::Once,
    );
    run(
        vm,
        "\
import _signal as s
events = []
s.signal(s.SIGUSR1, lambda *args: events.append(args))
old = s.pthread_sigmask(s.SIG_BLOCK, {s.SIGUSR1})
try:
    s.pthread_kill(thread_id, s.SIGUSR1)
    assert s.SIGUSR1 in s.sigpending()
    assert events == []
    assert s.sigwait({s.SIGUSR1}) == s.SIGUSR1
    assert s.SIGUSR1 not in s.sigpending()
finally:
    s.pthread_sigmask(s.SIG_SETMASK, old)
assert events == []
",
    );
    sender.finish();

    let globals = run(
        vm,
        "import _signal as s\nevents = []\ns.signal(s.SIGALRM, lambda n, f: events.append(n))\n",
    );
    let module = value(vm, globals, "s");
    let sender = SignalSender::start(
        current_thread(),
        libc::SIGALRM,
        Duration::from_millis(5),
        Delivery::UntilStopped,
    );
    assert_eq!(method(vm, module, "pause", &[]), Ok(Value::NONE));
    sender.finish();
    vm.service_poll().expect("flush any final directed pulse");
    let events = value(vm, globals, "events");
    let events = Gc::<list::List>::exact(events).expect("events");
    assert!(
        list::len(events) > 0,
        "pause returned without running its signal handler"
    );

    run(
        vm,
        "import _signal as s\ns.signal(s.SIGALRM, s.default_int_handler)\n",
    );
    let sender = SignalSender::start(
        current_thread(),
        libc::SIGALRM,
        Duration::from_millis(5),
        Delivery::Once,
    );
    run(
        vm,
        "try:\n    while True: pass\nexcept KeyboardInterrupt: pass\nelse: raise AssertionError('backward jumps did not poll')\n",
    );
    sender.finish();

    #[cfg(target_os = "linux")]
    {
        let native_code = native_thread_kill_code(libc::SIGRTMAX());
        let sender = SignalSender::start(
            current_thread(),
            libc::SIGRTMAX(),
            Duration::from_secs(3),
            Delivery::Once,
        );
        let source = "\
import _signal as s
assert s.SIGRTMIN == 34 and s.SIGRTMAX == 64
received = []
s.signal(s.SIGRTMAX, lambda n, f: received.append(n))
s.pthread_kill(thread_id, s.SIGRTMAX)
assert received == [64]
old = s.pthread_sigmask(s.SIG_BLOCK, {s.SIGRTMAX})
try:
    s.pthread_kill(thread_id, s.SIGRTMAX)
    info = s.sigwaitinfo({s.SIGRTMAX})
    assert type(info) is s.struct_siginfo and len(info) == 7
    assert info.si_signo == info[0] == s.SIGRTMAX
    assert info.si_code == NATIVE_SI_CODE
    assert s.sigtimedwait({s.SIGRTMAX}, 0) is None
    s.pthread_kill(thread_id, s.SIGRTMAX)
    assert s.sigtimedwait({s.SIGRTMAX}, 0).si_signo == s.SIGRTMAX
finally:
    s.pthread_sigmask(s.SIG_SETMASK, old)
try: s.sigtimedwait(set(), -1)
except ValueError as e: assert str(e) == 'timeout must be non-negative'
else: raise AssertionError('negative timeout accepted')
try: s.pidfd_send_signal(-1, 0, object())
except TypeError as e: assert str(e) == 'siginfo must be None'
else: raise AssertionError('non-None siginfo accepted')
try: s.pidfd_send_signal(-1, 0)
except OSError as e: assert e.errno in (9, 38)
else: raise AssertionError('invalid pidfd accepted')
"
        .replace("NATIVE_SI_CODE", &native_code.to_string());
        run(vm, &source);
        sender.finish();
    }
}

#[test]
fn siginterrupt_and_vm_teardown_restore_dispositions() {
    let environment = SignalEnvironment::new();
    let original = query_action(libc::SIGUSR1);
    let mut interp = bare_interpreter(normal_config());
    let vm = interp.main_context_mut();
    run(
        vm,
        "import _signal as s\ns.signal(s.SIGUSR1, lambda *args: None)\ns.siginterrupt(s.SIGUSR1, 0)\n",
    );
    assert_ne!(query_action(libc::SIGUSR1).sa_flags & libc::SA_RESTART, 0);
    // Keep the test baseline ignored while VM cleanup restores its snapshots.
    environment.disarm();
    vm.run_exit_hooks();
    drop(interp);
    let restored = query_action(libc::SIGUSR1);
    assert_eq!(restored.sa_sigaction, original.sa_sigaction);
    assert_eq!(
        restored.sa_flags & libc::SA_RESTART,
        original.sa_flags & libc::SA_RESTART
    );
    for number in 1..=last_signal() {
        // SAFETY: both masks were filled by sigaction and the number is in range.
        assert_eq!(
            // SAFETY: restored contains the initialized mask returned by sigaction.
            unsafe { libc::sigismember(&raw const restored.sa_mask, number) },
            // SAFETY: original is the initialised C disposition snapshot.
            unsafe { libc::sigismember(&raw const original.sa_mask, number) }
        );
    }
}
