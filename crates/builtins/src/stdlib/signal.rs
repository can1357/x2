//! Native `_signal` and the VM's deferred libc signal delivery.
//!
//! Only the atomic OS bridge is process-global (`bridge`); Python handlers, original
//! dispositions and timer/mask snapshots are rooted in a registered per-VM object.
//! The first live interpreter owns process signal handling. Other interpreters can
//! inspect signals but cannot replace handlers, matching main-interpreter restrictions.

mod bridge;
#[cfg(not(target_os = "emscripten"))]
mod fault;
#[cfg(target_os = "linux")]
mod linux;

use bridge::errno;
#[cfg(target_os = "linux")]
pub use linux::SIGINFO_TYPE;

use std::ffi::CStr;
use std::mem;

use abi::{Thread, Value};
#[cfg(not(target_os = "emscripten"))]
use objects::container;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, TypeFlags,
    call, instance, int, number, set, string, tuple,
};
use vm::{StateKey, TypeKey, VmThread, traceback};

/// Registry identity of the private, rooted signal state container.
pub static STATE_TYPE: TypeKey = TypeKey::new("_signal._state");
/// Root of the interpreter's signal-handler table and saved POSIX resources.
pub static SIGNAL_STATE: StateKey = StateKey::new("_signal");
/// Registry identity of the `OSError` subclass exported as `signal.ItimerError`.
pub static ITIMER_ERROR: TypeKey = TypeKey::new("signal.ItimerError");

#[cfg(target_os = "macos")]
const NSIG: i32 = 32;
#[cfg(any(target_os = "linux", target_os = "emscripten"))]
const NSIG: i32 = 65;
const SAVED: usize = NSIG as usize;
#[cfg(not(target_os = "emscripten"))]
const SAVED_MASK: usize = SAVED * 2;
#[cfg(not(target_os = "emscripten"))]
const SAVED_TIMERS: usize = SAVED_MASK + 1;
#[cfg(not(target_os = "emscripten"))]
const STATE_FIELDS: usize = SAVED_TIMERS + 3;
#[cfg(target_os = "emscripten")]
const STATE_FIELDS: usize = SAVED * 2;

/// The `_signal` part of `PyOS_AfterFork_Child`: forgets the signals tripped in the parent.
///
/// Called by `os.fork`/`os.forkpty` and by `_posixsubprocess` (with `preexec_fn`) in the
/// child before its `after_in_child` hooks; the signals' safe-point request is cleared. The
/// dispositions, handlers and wakeup descriptor are inherited unchanged, as in CPython.
pub fn after_fork_child(vm: &mut VmThread) {
    if bridge::owns(vm.interpreter_ptr()) {
        bridge::forget_pending();
        vm.rt.thread().clear_poll(abi::Thread::POLL_SIGNAL);
    }
}

/// `PyOS_InterruptOccurred`: true, and SIGINT's pending flag consumed (its Python handler
/// then does not run), when SIGINT arrived since the last check on the thread that handles
/// signals.
pub fn capi_interrupt_occurred(vm: &VmThread) -> bool {
    vm.is_main_thread() && bridge::owns(vm.interpreter_ptr()) && bridge::take(libc::SIGINT)
}

/// `PySignal_SetWakeupFd`: replaces the signal wakeup descriptor (negative: none, with
/// full-buffer warnings on) without `signal.set_wakeup_fd`'s checks; returns the previous one.
pub fn capi_set_wakeup_fd(fd: i32) -> i32 {
    bridge::wakeup(fd.max(-1), bridge::WakeupWarning::Enabled)
}

fn state(vm: &VmThread) -> Value {
    let value = vm.state(&SIGNAL_STATE);
    assert!(!value.is_unbound(), "signal startup installed state");
    value
}

fn field(vm: &VmThread, index: usize) -> Value {
    vm.rt
        .fields(state(vm))
        .expect("signal state fields")
        .get(index)
}

fn store(vm: &VmThread, index: usize, value: Value) {
    vm.rt
        .fields(state(vm))
        .expect("signal state fields")
        .set(&vm.rt, index, value);
}

/// `sigaction(2)`. Once `_x2.interrupt` installed its `SIGURG` handler, `SIGURG`'s
/// disposition is the one that handler forwards other deliveries to (ADR 0209).
///
/// # Safety
/// As `sigaction(2)`.
unsafe fn os_sigaction(
    number: i32,
    act: *const libc::sigaction,
    old: *mut libc::sigaction,
) -> i32 {
    #[cfg(not(target_os = "emscripten"))]
    // SAFETY: caller contract.
    return unsafe { pal::signal::kick::sigaction(number, act, old) };
    #[cfg(target_os = "emscripten")]
    // SAFETY: caller contract.
    unsafe {
        libc::sigaction(number, act, old)
    }
}

fn action(signum: i32) -> Result<libc::sigaction, i32> {
    // SAFETY: sigaction is a plain C structure; zeroing initialises its padding too.
    let mut result: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: result is writable and the null action asks only for the disposition.
    if unsafe { os_sigaction(signum, std::ptr::null(), &raw mut result) } < 0 {
        Err(errno())
    } else {
        Ok(result)
    }
}

fn error(rt: &mut Rt, number: i32, class: Option<Gc<Type>>) -> Raised {
    // SAFETY: strerror returns a valid NUL-terminated description for every errno.
    let description = unsafe { CStr::from_ptr(libc::strerror(number)) }.to_string_lossy();
    let message = match string::from_str(rt, &description) {
        Ok(value) => value,
        Err(raised) => return raised,
    };
    let number = Value::int(i64::from(number)).expect("errno fits immediate");
    let args = match tuple::from_slice(rt, &[number, message]) {
        Ok(args) => args,
        Err(raised) => return raised,
    };
    match class {
        Some(class) => rt.raise_class(class, ErrArg::Args(args)),
        None => rt.raise(Exc::OSError, ErrArg::Args(args)),
    }
}

fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn signum(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let number = c_int(rt, value)?;
    validate_signum(rt, number)?;
    Ok(number)
}

fn validate_signum(rt: &mut Rt, number: i32) -> PyResult<()> {
    if (1..NSIG).contains(&number) {
        Ok(())
    } else {
        Err(rt.raise(Exc::ValueError, "signal number out of range"))
    }
}

fn require_owner(vm: &mut VmThread, operation: &str) -> PyResult<()> {
    // Only the main thread of the interpreter that owns the bridge may change dispositions.
    if bridge::owns(vm.interpreter_ptr()) && vm.is_main_thread() {
        Ok(())
    } else {
        Err(vm.rt.raise(
            Exc::ValueError,
            format!("{operation} only works in main thread of the main interpreter"),
        ))
    }
}

fn save_action(vm: &mut VmThread, number: i32, old: &libc::sigaction) -> PyResult<()> {
    let slot = SAVED + number as usize;
    if !field(vm, slot).is_none() {
        return Ok(());
    }
    let handler = int::from_i128(&mut vm.rt, old.sa_sigaction as i128)?;
    let mask = save_mask(&mut vm.rt, old.sa_mask)?;
    let flags = Value::int(i64::from(old.sa_flags)).expect("flags fit immediate");
    #[cfg(target_os = "linux")]
    let restorer = match old.sa_restorer {
        Some(function) => int::from_i128(&mut vm.rt, function as *const () as usize as i128)?,
        None => Value::NONE,
    };
    #[cfg(not(target_os = "linux"))]
    let restorer = Value::NONE;
    let saved = tuple::from_slice(&mut vm.rt, &[handler, mask, flags, restorer])?;
    store(vm, slot, saved);
    Ok(())
}

fn set_action(vm: &mut VmThread, number: i32, handler: libc::sighandler_t) -> PyResult<()> {
    let old = action(number).map_err(|code| error(&mut vm.rt, code, None))?;
    save_action(vm, number, &old)?;
    // SAFETY: a zeroed sigaction with an empty mask and valid handler is a POSIX action.
    let mut replacement: libc::sigaction = unsafe { mem::zeroed() };
    replacement.sa_sigaction = handler;
    // Deliberately omit SA_RESTART: signal.signal enables syscall interruption.
    // SAFETY: number was validated; replacement and its empty signal mask are initialised.
    if unsafe { os_sigaction(number, &raw const replacement, std::ptr::null_mut()) } < 0 {
        return Err(error(&mut vm.rt, errno(), None));
    }
    Ok(())
}

fn make_state(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "_state",
            module: "_signal",
            doc: None,
            layout: instance::layout(STATE_FIELDS as u16),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&STATE_TYPE, ty);
    let value = instance::new(&mut vm.rt, ty)?;
    let fields = vm.rt.fields(value).expect("state fields");
    for index in 0..STATE_FIELDS {
        fields.set(&vm.rt, index, Value::NONE);
    }
    for number in 1..NSIG {
        let disposition = action(number).ok().map(|action| action.sa_sigaction);
        let handler = match disposition {
            Some(libc::SIG_DFL) => Value::int(0).expect("zero"),
            Some(libc::SIG_IGN) => Value::int(1).expect("one"),
            _ => Value::NONE,
        };
        fields.set(&vm.rt, number as usize, handler);
    }
    vm.set_state(&SIGNAL_STATE, value);
    Ok(())
}

/// Installs startup SIGINT handling without eagerly creating the `_signal` module.
/// Register this alongside the other builtin startup installers.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    if !vm.state(&SIGNAL_STATE).is_unbound() {
        return Ok(());
    }
    make_state(vm)?;
    // The handler's interpreter must be unpublished even during panic unwinding;
    // this cleanup uses only saved native state and never runs Python or raises.
    vm.at_teardown(cleanup);
    vm.set_signal_hook(Some(deliver));
    vm.set_interrupt_hook(Some(interrupt_main));
    // Signals belong to the main interpreter's main thread (CPython; ADR 0089).
    if !vm::interpreters::is_main(vm) || !bridge::claim(vm.interpreter_ptr()) {
        return Ok(());
    }
    vm.at_exit(finalize);
    // A sent SIGSEGV/SIGBUS takes the default action, as without Rust's handler: the
    // disposition Python code sees is `SIG_DFL`.
    #[cfg(not(target_os = "emscripten"))]
    fault::install();
    for number in [libc::SIGSEGV, libc::SIGBUS] {
        if field(vm, number as usize).is_none() {
            store(vm, number as usize, Value::int(0).expect("zero"));
        }
    }
    let result = (|| {
        if field(vm, libc::SIGINT as usize) == Value::int(0).expect("zero") {
            set_action(
                vm,
                libc::SIGINT,
                bridge::handler as *const () as libc::sighandler_t,
            )?;
            // MISSING is a private marker until init creates default_int_handler.
            store(vm, libc::SIGINT as usize, Value::MISSING);
        }
        for number in [libc::SIGPIPE, libc::SIGXFSZ] {
            if field(vm, number as usize) == Value::int(0).expect("zero") {
                set_action(vm, number, libc::SIG_IGN)?;
                store(vm, number as usize, Value::int(1).expect("one"));
            }
        }
        Ok(())
    })();
    if result.is_err() {
        cleanup(vm);
    }
    result
}

/// CPython's `_PySignal_Fini`, which `Py_FinalizeEx` runs after the `atexit` callbacks and
/// before the last finalizers: pending signals are dropped, every Python handler is cleared
/// (`None`), and signals that had one get the default disposition back. An
/// `_thread.interrupt_main()` from a later `__del__` then reports "Signal 2 ignored due to
/// race condition". Registered first among the exit hooks, so it runs last.
fn finalize(vm: &mut VmThread) {
    if !bridge::owns(vm.interpreter_ptr()) {
        return;
    }
    for number in 1..NSIG {
        bridge::take(number);
        let handler = field(vm, number as usize);
        if handler.is_none() {
            continue;
        }
        if !is_default_or_ignore(handler) {
            // SAFETY: a zeroed sigaction with an empty mask is the default disposition.
            let mut default: libc::sigaction = unsafe { mem::zeroed() };
            default.sa_sigaction = libc::SIG_DFL;
            // SAFETY: restoring the default disposition of a valid signal number.
            unsafe { os_sigaction(number, &raw const default, std::ptr::null_mut()) };
        }
        store(vm, number as usize, Value::NONE);
    }
}

/// `SIG_DFL` and `SIG_IGN` are exact immediate ints, unlike the lazy SIGINT handler marker.
const fn is_default_or_ignore(handler: Value) -> bool {
    handler.is_int() && matches!(handler.as_int(), 0 | 1)
}

fn cleanup(vm: &mut VmThread) {
    if !bridge::detach(vm.interpreter_ptr()) {
        return;
    }
    // Stop/restore timers before restoring dispositions, so a timer installed by
    // Python cannot fire with the embedding process's default terminating action.
    #[cfg(not(target_os = "emscripten"))]
    for which in 0..3 {
        if let Some(saved) = Gc::<tuple::Tuple>::exact(field(vm, SAVED_TIMERS + which)) {
            let timer = restore_timer(saved);
            // SAFETY: each saved timer was read from this OS timer before mutation.
            unsafe { libc::setitimer(which as i32, &raw const timer, std::ptr::null_mut()) };
        }
    }
    for number in 1..NSIG {
        let Some(saved) = Gc::<tuple::Tuple>::exact(field(vm, SAVED + number as usize)) else {
            continue;
        };
        // SAFETY: the tuple was saved from a valid sigaction and all C fields are restored.
        let mut old: libc::sigaction = unsafe { mem::zeroed() };
        old.sa_sigaction =
            int::to_i64(tuple::item(saved, 0)).expect("handler pointer") as libc::sighandler_t;
        old.sa_mask = restore_mask(tuple::item(saved, 1));
        old.sa_flags = int::to_i64(tuple::item(saved, 2)).expect("saved flags") as i32;
        #[cfg(target_os = "linux")]
        {
            let restorer = tuple::item(saved, 3);
            old.sa_restorer = if restorer.is_none() {
                None
            } else {
                let address = int::to_i64(restorer).expect("saved restorer pointer") as usize;
                // SAFETY: this exact non-null function pointer was saved from sa_restorer.
                Some(unsafe { mem::transmute::<usize, extern "C" fn()>(address) })
            };
        }
        // SAFETY: old is the original disposition for this valid number.
        unsafe { os_sigaction(number, &raw const old, std::ptr::null_mut()) };
    }
    #[cfg(not(target_os = "emscripten"))]
    if let saved_mask = field(vm, SAVED_MASK)
        && !saved_mask.is_none()
    {
        let mask = restore_mask(saved_mask);
        // SAFETY: restore this native thread's original valid signal mask.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const mask, std::ptr::null_mut()) };
    }
    vm.set_signal_hook(None);
    vm.set_interrupt_hook(None);
    vm.set_state(&SIGNAL_STATE, Value::UNBOUND);
    bridge::release();
}

/// Schedules a simulated signal for the next safe point without sending an OS signal.
/// Default and ignored dispositions are deliberately left alone (`PyErr_SetInterruptEx`).
pub fn interrupt_main(vm: &mut VmThread, number: i32) -> PyResult<()> {
    validate_signum(&mut vm.rt, number)?;
    install(vm)?;
    let handler = field(vm, number as usize);
    if !is_default_or_ignore(handler) && bridge::owns(vm.interpreter_ptr()) {
        bridge::trip(number);
    }
    Ok(())
}

fn callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}

fn deliver(vm: &mut VmThread) -> PyResult<()> {
    if !bridge::owns(vm.interpreter_ptr()) || !vm.is_main_thread() {
        return Ok(());
    }
    let wakeup_error = bridge::wakeup_error();
    if wakeup_error != 0 {
        let _ = error(&mut vm.rt, wakeup_error, None);
        traceback::write_unraisable_message(
            vm,
            Value::NONE,
            "Exception ignored while trying to write to the signal wakeup fd",
        );
    }
    for number in 1..NSIG {
        if !bridge::take(number) {
            continue;
        }
        let handler = field(vm, number as usize);
        let result = if handler == Value::MISSING {
            Err(vm.rt.raise(Exc::KeyboardInterrupt, ErrArg::Empty))
        } else if callable(&vm.rt, handler) {
            let frame = if vm.rt.thread().depth == 0 || vm.rt.thread().pc.is_null() {
                Value::NONE
            } else {
                let base = vm.rt.thread().base;
                let pc = vm.rt.thread().pc;
                // SAFETY: the published base/PC identify the interrupted live Python frame.
                match unsafe { traceback::live_frame(vm, base, pc) } {
                    Ok(frame) => frame,
                    Err(raised) => {
                        vm.rt.thread().request_poll(Thread::POLL_SIGNAL);
                        return Err(raised);
                    }
                }
            };
            call::call(
                &mut vm.rt,
                handler,
                &[Value::int(i64::from(number)).expect("signal"), frame],
                Value::NONE,
            )
            .map(drop)
        } else {
            // A disposition changed between OS delivery and this safe point.
            let _ = vm.rt.raise(
                Exc::OSError,
                format!("Signal {number} ignored due to race condition"),
            );
            traceback::write_unraisable_message(
                vm,
                Value::NONE,
                "Exception ignored while calling signal handler",
            );
            Ok(())
        };
        if let Err(raised) = result {
            vm.rt.thread().request_poll(Thread::POLL_SIGNAL);
            return Err(raised);
        }
    }
    if bridge::pending() {
        vm.rt.thread().request_poll(Thread::POLL_SIGNAL);
    }
    Ok(())
}

fn signal(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let number = c_int(rt, args[0])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    require_owner(vm, "signal")?;
    validate_signum(&mut vm.rt, number)?;
    let handler = args[1];
    let disposition = if callable(&vm.rt, handler) {
        bridge::handler as *const () as libc::sighandler_t
    } else if vm.rt.is_exact(handler, BuiltinType::Int) && int::to_i64(handler) == Some(1) {
        libc::SIG_IGN
    } else if vm.rt.is_exact(handler, BuiltinType::Int) && int::to_i64(handler) == Some(0) {
        libc::SIG_DFL
    } else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "signal handler must be signal.SIG_IGN, signal.SIG_DFL, or a callable object",
        ));
    };
    vm.service_poll()?;
    set_action(vm, number, disposition)?;
    let old = field(vm, number as usize);
    store(vm, number as usize, handler);
    Ok(old)
}

fn getsignal(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let number = signum(rt, value)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    Ok(field(unsafe { VmThread::from_rt(rt) }, number as usize))
}

fn default_int_handler(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    c_int(rt, args[0])?;
    Err(rt.raise(Exc::KeyboardInterrupt, ErrArg::Empty))
}

fn raise_signal(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let number = c_int(rt, value)?;
    // SAFETY: raise accepts any C int and reports an invalid number through errno.
    if unsafe { libc::raise(number) } != 0 {
        return Err(error(rt, errno(), None));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()?;
    Ok(Value::NONE)
}

fn strsignal(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let number = signum(rt, value)?;
    // SAFETY: strsignal accepts every validated signal number.
    let text = unsafe { libc::strsignal(number) };
    if text.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: non-null strsignal results are NUL-terminated static descriptions.
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    string::from_str(rt, &text)
}

fn empty_mask() -> libc::sigset_t {
    // SAFETY: sigset_t is plain C storage; sigemptyset initialises its opaque fields.
    let mut mask: libc::sigset_t = unsafe { mem::zeroed() };
    // SAFETY: mask is writable, aligned storage of the exact required size.
    unsafe { libc::sigemptyset(&raw mut mask) };
    mask
}

fn save_mask(rt: &mut Rt, mask: libc::sigset_t) -> PyResult<Value> {
    let mut values = [Value::NONE; NSIG as usize - 1];
    let mut count = 0;
    for number in 1..NSIG {
        // SAFETY: mask is initialised, and the number is within the platform's range.
        if unsafe { libc::sigismember(&raw const mask, number) } == 1 {
            values[count] = Value::int(i64::from(number)).expect("signal");
            count += 1;
        }
    }
    tuple::from_slice(rt, &values[..count])
}

fn restore_mask(value: Value) -> libc::sigset_t {
    let saved = Gc::<tuple::Tuple>::exact(value).expect("saved signal mask");
    let mut mask = empty_mask();
    for value in tuple::as_slice(&saved) {
        let number = value.as_int() as libc::c_int;
        // SAFETY: these signal numbers were read from this platform's valid sigset_t.
        unsafe { libc::sigaddset(&raw mut mask, number) };
    }
    mask
}

fn signal_set(rt: &mut Rt, mask: libc::sigset_t) -> PyResult<Value> {
    let result = set::new(rt)?;
    let values = Gc::<set::Set>::downcast(result).expect("set");
    for number in 1..NSIG {
        // SAFETY: mask is an initialised sigset_t and number is in the platform range.
        if unsafe { libc::sigismember(&raw const mask, number) } == 1 {
            set::add(rt, values, Value::int(i64::from(number)).expect("signal"))?;
        }
    }
    Ok(result)
}

fn valid_signals(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let mut mask = empty_mask();
    // SAFETY: mask is writable and properly aligned.
    if unsafe { libc::sigfillset(&raw mut mask) } < 0 {
        return Err(error(rt, errno(), None));
    }
    signal_set(rt, mask)
}

fn set_wakeup_fd(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let keyword_count = keywords.map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "set_wakeup_fd() takes at most 2 arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("set_wakeup_fd() takes exactly 1 positional argument ({positional} given)"),
        ));
    }
    let mut warning = bridge::WakeupWarning::Enabled;
    if let Some(names) = keywords {
        for index in 0..keyword_count {
            let name = tuple::item(names, index);
            if !crate::module::name_is(name, "warn_on_full_buffer") {
                let name = Gc::<string::Str>::downcast(name).expect("keyword string");
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "set_wakeup_fd() got an unexpected keyword argument '{}'",
                        *name
                    ),
                ));
            }
            warning = if number::truthy(rt, args[positional + index])? {
                bridge::WakeupWarning::Enabled
            } else {
                bridge::WakeupWarning::Disabled
            };
        }
    }
    let fd = c_int(rt, args[0])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    require_owner(vm, "set_wakeup_fd")?;
    if fd != -1 {
        // SAFETY: fcntl validates any integer fd without accessing user memory.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(error(&mut vm.rt, errno(), None));
        }
        if flags & libc::O_NONBLOCK == 0 {
            return Err(vm.rt.raise(
                Exc::ValueError,
                format!("the fd {fd} must be in non-blocking mode"),
            ));
        }
    }
    let old = bridge::wakeup(fd, warning);
    int::from_i64(&mut vm.rt, i64::from(old))
}

#[cfg(not(target_os = "emscripten"))]
fn alarm(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let seconds = c_int(rt, value)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    prepare_timer(unsafe { VmThread::from_rt(rt) }, libc::ITIMER_REAL)?;
    // SAFETY: alarm takes an unsigned number of seconds (negative C ints wrap in CPython).
    let old = unsafe { libc::alarm(seconds as libc::c_uint) };
    int::from_i64(rt, i64::from(old))
}

#[cfg(not(target_os = "emscripten"))]
fn pause(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    // SAFETY: pause has no arguments and returns after a handled POSIX signal, which
    // includes `_x2.interrupt`'s (ADR 0209); it touches no interpreter state, so it runs
    // with the GIL released.
    crate::stdlib::release::interruptible(&mut vm.rt, || unsafe { libc::pause() });
    vm.service_poll()?;
    Ok(Value::NONE)
}

/// `_PyTime_FromSecondsObject(value, _PyTime_ROUND_CEILING)` as nanoseconds.
#[cfg(not(target_os = "emscripten"))]
fn seconds_nanos(rt: &mut Rt, value: Value) -> PyResult<i64> {
    super::time::object_to_ns(rt, value, 1_000_000_000, super::time::Round::Ceiling)
}

#[cfg(not(target_os = "emscripten"))]
fn timeval(rt: &mut Rt, value: Value) -> PyResult<libc::timeval> {
    let nanoseconds = seconds_nanos(rt, value)?;
    // Ceiling division must retain the sign of tiny negative delays: -0.1 ns -> 0.
    let microseconds = nanoseconds.div_euclid(1000) + i64::from(nanoseconds.rem_euclid(1000) != 0);
    Ok(libc::timeval {
        tv_sec: microseconds.div_euclid(1_000_000) as libc::time_t,
        tv_usec: microseconds.rem_euclid(1_000_000) as libc::suseconds_t,
    })
}

#[cfg(not(target_os = "emscripten"))]
fn timer_result(rt: &mut Rt, timer: &libc::itimerval) -> PyResult<Value> {
    let seconds = |time: &libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1_000_000.0;
    tuple::from_slice(
        rt,
        &[
            Value::from_f64(seconds(&timer.it_value)),
            Value::from_f64(seconds(&timer.it_interval)),
        ],
    )
}

#[cfg(not(target_os = "emscripten"))]
fn timer_error(vm: &mut VmThread, code: i32) -> Raised {
    let class = vm
        .registered_type(&ITIMER_ERROR)
        .expect("_signal initialised ItimerError");
    error(&mut vm.rt, code, Some(class))
}

#[cfg(not(target_os = "emscripten"))]
fn prepare_timer(vm: &mut VmThread, which: i32) -> PyResult<()> {
    if !(0..3).contains(&which)
        || !bridge::owns(vm.interpreter_ptr())
        || !field(vm, SAVED_TIMERS + which as usize).is_none()
    {
        return Ok(());
    }
    // SAFETY: itimerval contains only integer C fields and will be filled by getitimer.
    let mut timer: libc::itimerval = unsafe { mem::zeroed() };
    // SAFETY: which is a valid timer and timer is writable.
    if unsafe { libc::getitimer(which, &raw mut timer) } < 0 {
        return Err(error(&mut vm.rt, errno(), None));
    }
    let first = int::from_i64(&mut vm.rt, timer.it_value.tv_sec)?;
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`suseconds_t` is `i32` on macOS")
    )]
    let second = int::from_i64(&mut vm.rt, i64::from(timer.it_value.tv_usec))?;
    let third = int::from_i64(&mut vm.rt, timer.it_interval.tv_sec)?;
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`suseconds_t` is `i32` on macOS")
    )]
    let fourth = int::from_i64(&mut vm.rt, i64::from(timer.it_interval.tv_usec))?;
    let saved = tuple::from_slice(&mut vm.rt, &[first, second, third, fourth])?;
    store(vm, SAVED_TIMERS + which as usize, saved);
    Ok(())
}

#[cfg(not(target_os = "emscripten"))]
fn restore_timer(saved: Gc<tuple::Tuple>) -> libc::itimerval {
    libc::itimerval {
        it_value: libc::timeval {
            tv_sec: int::to_i64(tuple::item(saved, 0)).expect("saved seconds") as libc::time_t,
            tv_usec: int::to_i64(tuple::item(saved, 1)).expect("saved microseconds")
                as libc::suseconds_t,
        },
        it_interval: libc::timeval {
            tv_sec: int::to_i64(tuple::item(saved, 2)).expect("saved seconds") as libc::time_t,
            tv_usec: int::to_i64(tuple::item(saved, 3)).expect("saved microseconds")
                as libc::suseconds_t,
        },
    }
}

#[cfg(not(target_os = "emscripten"))]
fn setitimer(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let which = c_int(rt, args[0])?;
    let delay = timeval(rt, args[1])?;
    let interval = match args.get(2) {
        Some(&value) => timeval(rt, value)?,
        None => libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
    };
    let timer = libc::itimerval {
        it_value: delay,
        it_interval: interval,
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    prepare_timer(vm, which)?;
    // SAFETY: itimerval consists only of integer C fields initialised by setitimer.
    let mut old: libc::itimerval = unsafe { mem::zeroed() };
    // SAFETY: both timer structures are live; the OS validates which and negative delays.
    if unsafe { libc::setitimer(which, &raw const timer, &raw mut old) } < 0 {
        return Err(timer_error(vm, errno()));
    }
    timer_result(&mut vm.rt, &old)
}

#[cfg(not(target_os = "emscripten"))]
fn getitimer(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let which = c_int(rt, value)?;
    // SAFETY: getitimer fills this plain C structure on success.
    let mut old: libc::itimerval = unsafe { mem::zeroed() };
    // SAFETY: old is writable; the OS validates which.
    if unsafe { libc::getitimer(which, &raw mut old) } < 0 {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        return Err(timer_error(unsafe { VmThread::from_rt(rt) }, errno()));
    }
    timer_result(rt, &old)
}

fn siginterrupt(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let number = c_int(rt, args[0])?;
    let flag = c_int(rt, args[1])?;
    validate_signum(rt, number)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mut current = action(number).map_err(|code| error(&mut vm.rt, code, None))?;
    save_action(vm, number, &current)?;
    if flag == 0 {
        current.sa_flags |= libc::SA_RESTART;
    } else {
        current.sa_flags &= !libc::SA_RESTART;
    }
    // SAFETY: current was read from this signal's disposition and only SA_RESTART changed.
    if unsafe { os_sigaction(number, &raw const current, std::ptr::null_mut()) } < 0 {
        return Err(error(&mut vm.rt, errno(), None));
    }
    Ok(Value::NONE)
}

/// Converts a Python signal iterable with CPython's range errors and glibc-reserved warnings.
#[cfg(not(target_os = "emscripten"))]
pub(crate) fn convert_mask(rt: &mut Rt, value: Value) -> PyResult<libc::sigset_t> {
    let mut mask = empty_mask();
    let iterator = container::iter(rt, value)?;
    while let Some(item) = container::next(rt, iterator)? {
        let item = number::index(rt, item)?;
        // CPython's sigset converter replaces integer overflow with its range error.
        let number = int::to_i64(item).unwrap_or(-1);
        if !(1..i64::from(NSIG)).contains(&number) {
            return Err(rt.raise(
                Exc::ValueError,
                format!("signal number {number} out of range [1; {}]", NSIG - 1),
            ));
        }
        // SAFETY: number is in the valid range; mask was initialised above.
        if unsafe { libc::sigaddset(&raw mut mask, number as libc::c_int) } < 0 {
            let code = errno();
            if code != libc::EINVAL {
                return Err(error(rt, code, None));
            }
            // glibc reserves two in-range real-time signals for its threading
            // implementation. CPython accepts them with a warning, not an error.
            // SAFETY: native entry points receive the executing thread's linked runtime.
            let vm = unsafe { VmThread::from_rt(rt) };
            let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
            vm.warn(
                category,
                &format!("invalid signal number {number}, please use valid_signals()"),
                1,
            )?;
        }
    }
    Ok(mask)
}

#[cfg(not(target_os = "emscripten"))]
fn pthread_sigmask(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let how = c_int(rt, args[0])?;
    let mask = convert_mask(rt, args[1])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if bridge::owns(vm.interpreter_ptr()) && field(vm, SAVED_MASK).is_none() {
        let mut original = empty_mask();
        // SAFETY: a null mask queries the calling thread's signal mask.
        let result =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut original) };
        if result != 0 {
            return Err(error(&mut vm.rt, result, None));
        }
        let saved = save_mask(&mut vm.rt, original)?;
        store(vm, SAVED_MASK, saved);
    }
    let mut previous = empty_mask();
    // SAFETY: mask is initialised and previous is writable; POSIX validates how.
    let result = unsafe { libc::pthread_sigmask(how, &raw const mask, &raw mut previous) };
    if result != 0 {
        return Err(error(&mut vm.rt, result, None));
    }
    vm.service_poll()?;
    signal_set(&mut vm.rt, previous)
}

#[cfg(not(target_os = "emscripten"))]
fn sigpending(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let mut pending = empty_mask();
    // SAFETY: pending is a writable sigset_t.
    if unsafe { libc::sigpending(&raw mut pending) } < 0 {
        return Err(error(rt, errno(), None));
    }
    signal_set(rt, pending)
}

#[cfg(not(target_os = "emscripten"))]
fn sigwait(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let mask = convert_mask(rt, value)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let (result, number) = unsafe { VmThread::from_rt(rt) }.allow_threads(move || {
        let mut number = 0;
        // SAFETY: mask is initialised and number is writable; sigwait touches no interpreter
        // state, so other threads run (and may send the awaited signal) meanwhile.
        let result = unsafe { libc::sigwait(&raw const mask, &raw mut number) };
        (result, number)
    });
    if result != 0 {
        return Err(error(rt, result, None));
    }
    int::from_i64(rt, i64::from(number))
}

#[cfg(not(target_os = "emscripten"))]
fn pthread_kill(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = number::index(rt, args[0])?;
    let id = if let Some(value) = int::to_i64(id) {
        value as u64
    } else {
        int::with_big(id, |integer| {
            let low = integer.iter_u64_digits().next().unwrap_or(0);
            if integer.sign() == num_bigint::Sign::Minus {
                low.wrapping_neg()
            } else {
                low
            }
        })
    };
    let number = c_int(rt, args[1])?;
    if !(0..NSIG).contains(&number) {
        return Err(error(rt, libc::EINVAL, None));
    }
    // SAFETY: pthread_self has no preconditions.
    let current = unsafe { libc::pthread_self() };
    // Do not dereference an arbitrary integer as Darwin pthread_t: only the idents of
    // threads running this interpreter name a live thread.
    // SAFETY: native entry points receive the executing thread's linked runtime.
    if id != current as usize as u64 && !unsafe { VmThread::from_rt(rt) }.is_thread_ident(id) {
        return Err(error(rt, libc::ESRCH, None));
    }
    let target = id as libc::pthread_t;
    // SAFETY: target is a live pthread_t of this interpreter and number was validated.
    let result = unsafe { libc::pthread_kill(target, number) };
    if result != 0 {
        return Err(error(rt, result, None));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()?;
    Ok(Value::NONE)
}

/// Creates the lazy `_signal` module; startup handling is installed separately.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    install(vm)?;
    let module = crate::module::new(vm, "_signal")?;
    #[cfg(not(target_os = "emscripten"))]
    let constants = CONSTANTS.iter().chain(PLATFORM_CONSTANTS);
    #[cfg(target_os = "emscripten")]
    let constants = CONSTANTS;
    for &(name, number) in constants {
        crate::module::add(
            vm,
            module,
            name,
            Value::int(i64::from(number)).expect("signal constant"),
        )?;
    }
    for definition in METHODS {
        let function = crate::module::native(&mut vm.rt, module, definition)?;
        if definition.name == "default_int_handler"
            && field(vm, libc::SIGINT as usize) == Value::MISSING
        {
            store(vm, libc::SIGINT as usize, function);
        }
    }
    #[cfg(target_os = "linux")]
    linux::install(vm, module)?;
    #[cfg(not(target_os = "emscripten"))]
    {
        let error_type = if let Some(ty) = vm.registered_type(&ITIMER_ERROR) {
            ty
        } else {
            let base = vm.rt.ty(BuiltinType::OSError);
            let ty = typeops::new_static_type(
                &mut vm.rt,
                &StaticTypeSpec {
                    name: "ItimerError",
                    module: "signal",
                    doc: None,
                    layout: base.layout(),
                    flags: TypeFlags::BASE_TYPE,
                    methods: &[],
                },
                &[base],
            )?;
            vm.register_type(&ITIMER_ERROR, ty);
            ty
        };
        let error_value = error_type.value(&vm.rt);
        crate::module::add(vm, module, "ItimerError", error_value)?;
    }
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method(
        "signal",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: signal,
        },
    ),
    MethodDef::method("getsignal", NativeFn::OneArg(getsignal)),
    MethodDef::method(
        "default_int_handler",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: default_int_handler,
        },
    ),
    MethodDef::method("raise_signal", NativeFn::OneArg(raise_signal)),
    MethodDef::method("strsignal", NativeFn::OneArg(strsignal)),
    MethodDef::method("valid_signals", NativeFn::NoArgs(valid_signals)),
    MethodDef::method("set_wakeup_fd", NativeFn::Keywords(set_wakeup_fd)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("alarm", NativeFn::OneArg(alarm)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("pause", NativeFn::NoArgs(pause)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "setitimer",
        NativeFn::Positional {
            min: 2,
            max: 3,
            f: setitimer,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("getitimer", NativeFn::OneArg(getitimer)),
    MethodDef::method(
        "siginterrupt",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: siginterrupt,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "pthread_kill",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: pthread_kill,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "pthread_sigmask",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: pthread_sigmask,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("sigpending", NativeFn::NoArgs(sigpending)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("sigwait", NativeFn::OneArg(sigwait)),
];

static CONSTANTS: &[(&str, i32)] = &[
    ("NSIG", NSIG),
    ("SIG_DFL", 0),
    ("SIG_IGN", 1),
    ("SIGHUP", libc::SIGHUP),
    ("SIGINT", libc::SIGINT),
    ("SIGQUIT", libc::SIGQUIT),
    ("SIGILL", libc::SIGILL),
    ("SIGTRAP", libc::SIGTRAP),
    ("SIGABRT", libc::SIGABRT),
    ("SIGIOT", libc::SIGABRT),
    ("SIGFPE", libc::SIGFPE),
    ("SIGKILL", libc::SIGKILL),
    ("SIGBUS", libc::SIGBUS),
    ("SIGSEGV", libc::SIGSEGV),
    ("SIGSYS", libc::SIGSYS),
    ("SIGPIPE", libc::SIGPIPE),
    ("SIGALRM", libc::SIGALRM),
    ("SIGTERM", libc::SIGTERM),
    ("SIGURG", libc::SIGURG),
    ("SIGSTOP", libc::SIGSTOP),
    ("SIGTSTP", libc::SIGTSTP),
    ("SIGCONT", libc::SIGCONT),
    ("SIGCHLD", libc::SIGCHLD),
    ("SIGTTIN", libc::SIGTTIN),
    ("SIGTTOU", libc::SIGTTOU),
    ("SIGIO", libc::SIGIO),
    ("SIGXCPU", libc::SIGXCPU),
    ("SIGXFSZ", libc::SIGXFSZ),
    ("SIGVTALRM", libc::SIGVTALRM),
    ("SIGPROF", libc::SIGPROF),
    ("SIGWINCH", libc::SIGWINCH),
    ("SIGUSR1", libc::SIGUSR1),
    ("SIGUSR2", libc::SIGUSR2),
    #[cfg(not(target_os = "emscripten"))]
    ("SIG_BLOCK", libc::SIG_BLOCK),
    #[cfg(not(target_os = "emscripten"))]
    ("SIG_UNBLOCK", libc::SIG_UNBLOCK),
    #[cfg(not(target_os = "emscripten"))]
    ("SIG_SETMASK", libc::SIG_SETMASK),
    #[cfg(not(target_os = "emscripten"))]
    ("ITIMER_REAL", libc::ITIMER_REAL),
    #[cfg(not(target_os = "emscripten"))]
    ("ITIMER_VIRTUAL", libc::ITIMER_VIRTUAL),
    #[cfg(not(target_os = "emscripten"))]
    ("ITIMER_PROF", libc::ITIMER_PROF),
];

#[cfg(target_os = "macos")]
static PLATFORM_CONSTANTS: &[(&str, i32)] = &[("SIGEMT", libc::SIGEMT), ("SIGINFO", libc::SIGINFO)];

#[cfg(target_os = "linux")]
static PLATFORM_CONSTANTS: &[(&str, i32)] = &[
    ("SIGCLD", libc::SIGCHLD),
    ("SIGPOLL", libc::SIGIO),
    ("SIGPWR", libc::SIGPWR),
    ("SIGSTKFLT", libc::SIGSTKFLT),
];

const MODULE_DOC: &str = "This module provides mechanisms to use signal handlers in Python.\n\nFunctions:\n\nalarm() -- cause SIGALRM after a specified time [Unix only]\nsetitimer() -- cause a signal (described below) after a specified\n               float time and the timer may restart then [Unix only]\ngetitimer() -- get current value of timer [Unix only]\nsignal() -- set the action for a given signal\ngetsignal() -- get the signal action for a given signal\npause() -- wait until a signal arrives [Unix only]\ndefault_int_handler() -- default SIGINT handler\n\nsignal constants:\nSIG_DFL -- used to refer to the system default handler\nSIG_IGN -- used to ignore the signal\nNSIG -- number of defined signals\nSIGINT, SIGTERM, etc. -- signal numbers\n\nitimer constants:\nITIMER_REAL -- decrements in real time, and delivers SIGALRM upon\n               expiration\nITIMER_VIRTUAL -- decrements only when the process is executing,\n               and delivers SIGVTALRM upon expiration\nITIMER_PROF -- decrements both when the process is executing and\n               when the system is executing on behalf of the process.\n               Coupled with ITIMER_VIRTUAL, this timer is usually\n               used to profile the time spent by the application\n               in user and kernel space. SIGPROF is delivered upon\n               expiration.\n\n\n*** IMPORTANT NOTICE ***\nA signal handler function is called with two arguments:\nthe first is the signal number, the second is the interrupted stack frame.";
