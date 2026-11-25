//! File descriptors, process identities, process replacement and interpreter-safe fork.

use super::*;
use crate::stdlib::release;
#[cfg(not(target_os = "emscripten"))]
use vm::StateKey;

/// Root of the private per-interpreter POSIX at-fork callback lists.
#[cfg(not(target_os = "emscripten"))]
pub static ATFORK_STATE: StateKey = StateKey::new("posix.atfork");

/// Installs descriptor and process services and private at-fork state.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    #[cfg(not(target_os = "emscripten"))]
    if vm.state(&ATFORK_STATE).is_unbound() {
        let mut callbacks = [Value::NONE; 3];
        for value in &mut callbacks {
            *value = list::from_slice(&mut vm.rt, &[])?;
        }
        let callbacks = tuple::from_slice(&mut vm.rt, &callbacks)?;
        vm.set_state(&ATFORK_STATE, callbacks);
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    let value = dict::new(&mut vm.rt)?;
    let mapping = Gc::<dict::Dict>::exact(value).expect("dict");
    for &(name, number) in SYSCONF_NAMES {
        let name = string::from_str(&mut vm.rt, name)?;
        let number = int::from_i64(&mut vm.rt, i64::from(number))?;
        dict::setitem(&mut vm.rt, mapping, name, number)?;
    }
    crate::module::add(vm, module, "sysconf_names", value)?;
    Ok(())
}

fn open(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, flags, mode, directory] = bind(
        rt,
        "open",
        args,
        names,
        ["path", "flags", "mode", "dir_fd"],
        2,
        3,
    )?;
    let value = path(rt, value, "open", PathKind::Plain)?;
    let flags = fd(rt, flags)?;
    let mode = fd(rt, default(mode, Value::int(0o777).expect("mode")))? as libc::mode_t;
    let directory = dir_fd(rt, directory)?;
    let flags = flags | libc::O_CLOEXEC;
    let audit_flags = int::from_i64(rt, i64::from(flags))?;
    super::audit(rt, "open", &[value.value, Value::NONE, audit_flags])?;
    let descriptor = super::fd::open_path(rt, &value, flags, mode, directory)?;
    int::from_i64(rt, i64::from(descriptor))
}

fn close(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "close", args, names, ["fd"], 1, 1)?;
    let descriptor = fd(rt, value)?;
    super::fd::close(rt, descriptor)?;
    Ok(Value::NONE)
}

fn read(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let length = index_i64(rt, args[1], "C ssize_t")?;
    if length < 0 {
        return Err(os_error(rt, libc::EINVAL, Value::NONE, Value::NONE));
    }
    let length = usize::try_from(length).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })?;
    // Straight into the result's payload, without an intermediate buffer.
    bytes::from_filled(rt, length, |rt, payload| {
        super::fd::read_uninit(rt, descriptor, payload)
    })?
    .map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))
}

fn write(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let data = crate::stdlib::release::HeldBytes::new(rt, args[1])?;
    let result = super::fd::write(rt, descriptor, data.as_slice());
    data.release(rt);
    match result? {
        Ok(count) => int::from_i64(rt, count as i64),
        Err(errno) => Err(os_error(rt, errno, Value::NONE, Value::NONE)),
    }
}

fn lseek(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let offset = integer(rt, args[1])?;
    let whence = fd(rt, args[2])?;
    let offset = super::fd::seek(rt, descriptor, offset, whence)?;
    int::from_i64(rt, offset)
}

fn fsync(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "fsync", args, names, ["fd"], 1, 1)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, value)?;
    super::fd::sync(rt, descriptor)?;
    Ok(Value::NONE)
}

fn ftruncate(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let length = integer(rt, args[1])?;
    let audit_descriptor = int::from_i64(rt, i64::from(descriptor))?;
    let audit_length = int::from_i64(rt, length)?;
    super::audit(rt, "os.truncate", &[audit_descriptor, audit_length])?;
    super::fd::truncate(rt, descriptor, length)?;
    Ok(Value::NONE)
}

fn truncate(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, length] = bind(rt, "truncate", args, names, ["path", "length"], 2, 2)?;
    let source = path_or_fd(rt, value, "truncate")?;
    let length = integer(rt, length)? as libc::off_t;
    let audit_path = match &source {
        PathOrFd::Descriptor(descriptor, _) => int::from_i64(rt, i64::from(*descriptor))?,
        PathOrFd::Path(value) => value.value,
    };
    let audit_length = int::from_i64(rt, length)?;
    super::audit(rt, "os.truncate", &[audit_path, audit_length])?;
    match source {
        PathOrFd::Descriptor(descriptor, _) => {
            // Any descriptor, -1 included, as CPython 3.15 does (`os_ftruncate_impl`); a
            // failure is reported without a filename.
            super::fd::truncate(rt, descriptor, length)?;
            Ok(Value::NONE)
        }
        PathOrFd::Path(value) => {
            let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
            let name: &CStr = resolved.as_ref();
            // CPython releases the GIL around `truncate` and does not retry `EINTR`.
            let result = release::released(rt, || {
                // SAFETY: the pathname is terminated and length is a scalar.
                release::check(unsafe { libc::truncate(name.as_ptr(), length) })
            });
            released_status(rt, result, value.value, Value::NONE)
        }
    }
}

fn dup(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = fd(rt, value)?;
    // SAFETY: fcntl's F_DUPFD_CLOEXEC command consumes a scalar minimum descriptor.
    let result = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 0) };
    if result < 0 {
        Err(last_error(rt, Value::NONE, Value::NONE))
    } else {
        int::from_i64(rt, i64::from(result))
    }
}

fn dup2(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, target, inheritable] =
        bind(rt, "dup2", args, names, ["fd", "fd2", "inheritable"], 2, 3)?;
    let source = fd(rt, source)?;
    let target = fd(rt, target)?;
    let inheritable = number::truthy(rt, default(inheritable, Value::TRUE))?;
    // Closing an open target may block, so CPython releases the GIL; like `close`, an
    // interrupted dup2 is not retried.
    let result = release::released(rt, || {
        // SAFETY: dup2 consumes two descriptors and validates them.
        release::check(unsafe { libc::dup2(source, target) })
    });
    let result = result.map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))?;
    set_flag(
        rt,
        target,
        libc::F_GETFD,
        libc::F_SETFD,
        libc::FD_CLOEXEC,
        FlagState::from_enabled(!inheritable),
    )?;
    int::from_i64(rt, i64::from(result))
}

fn pipe(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut descriptors = [0; 2];
    // SAFETY: the two-element array provides pipe's two writable descriptor slots.
    let result = unsafe { libc::pipe(descriptors.as_mut_ptr()) };
    if result < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    noninheritable_pair(rt, descriptors)
}

fn noninheritable_pair(rt: &mut Rt, descriptors: [i32; 2]) -> PyResult<Value> {
    let configure = (|| {
        for descriptor in descriptors {
            set_flag(
                rt,
                descriptor,
                libc::F_GETFD,
                libc::F_SETFD,
                libc::FD_CLOEXEC,
                FlagState::Set,
            )?;
        }
        Ok(())
    })();
    if let Err(error) = configure {
        close_pair(descriptors);
        return Err(error);
    }
    let first = int::from_i64(rt, i64::from(descriptors[0]))?;
    let second = int::from_i64(rt, i64::from(descriptors[1]))?;
    let result = tuple::from_slice(rt, &[first, second]);
    if result.is_err() {
        close_pair(descriptors);
    }
    result
}

fn close_pair(descriptors: [i32; 2]) {
    // SAFETY: the caller exclusively owns both descriptors and relinquishes them here.
    unsafe {
        libc::close(descriptors[0]);
        libc::close(descriptors[1]);
    }
}

#[cfg(not(target_os = "emscripten"))]
fn openpty(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut descriptors = [-1; 2];
    let (master, slave) = descriptors.split_at_mut(1);
    // SAFETY: both descriptor outputs are writable; null optional arguments request
    // the platform's default terminal name, settings and window size.
    let result = unsafe {
        libc::openpty(
            master.as_mut_ptr(),
            slave.as_mut_ptr(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    };
    if result < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    noninheritable_pair(rt, descriptors)
}

fn isatty(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = fd(rt, value)?;
    // SAFETY: isatty consumes only an integer descriptor.
    Ok(boolean(unsafe { libc::isatty(descriptor) } != 0))
}

fn flags(rt: &mut Rt, descriptor: i32, command: i32) -> PyResult<i32> {
    // SAFETY: the get commands used here do not require a third argument.
    let result = unsafe { libc::fcntl(descriptor, command) };
    if result < 0 {
        Err(last_error(rt, Value::NONE, Value::NONE))
    } else {
        Ok(result)
    }
}

enum FlagState {
    Set,
    Clear,
}

impl FlagState {
    const fn from_enabled(enabled: bool) -> Self {
        if enabled { Self::Set } else { Self::Clear }
    }
}

fn set_flag(
    rt: &mut Rt,
    descriptor: i32,
    get: i32,
    set: i32,
    flag: i32,
    state: FlagState,
) -> PyResult<Value> {
    let old = flags(rt, descriptor, get)?;
    let new = match state {
        FlagState::Set => old | flag,
        FlagState::Clear => old & !flag,
    };
    // SAFETY: the set commands used here consume the scalar flags argument.
    let result = unsafe { libc::fcntl(descriptor, set, new) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn get_inheritable(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = fd(rt, value)?;
    Ok(boolean(
        flags(rt, descriptor, libc::F_GETFD)? & libc::FD_CLOEXEC == 0,
    ))
}

fn set_inheritable(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let inherit = number::truthy(rt, args[1])?;
    set_flag(
        rt,
        descriptor,
        libc::F_GETFD,
        libc::F_SETFD,
        libc::FD_CLOEXEC,
        FlagState::from_enabled(!inherit),
    )
}

fn get_blocking(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = fd(rt, value)?;
    Ok(boolean(
        flags(rt, descriptor, libc::F_GETFL)? & libc::O_NONBLOCK == 0,
    ))
}

fn set_blocking(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let blocking = number::truthy(rt, args[1])?;
    set_flag(
        rt,
        descriptor,
        libc::F_GETFL,
        libc::F_SETFL,
        libc::O_NONBLOCK,
        FlagState::from_enabled(!blocking),
    )
}

macro_rules! identity {
    ($name:ident) => {
        fn $name(rt: &mut Rt, _: Value) -> PyResult<Value> {
            // SAFETY: the libc identity accessor has no arguments or preconditions.
            let result = unsafe { libc::$name() };
            int::from_i64(rt, result as i64)
        }
    };
}
identity!(getpid);
#[cfg(not(target_os = "emscripten"))]
identity!(getppid);

fn trace_getpid(
    rt: &mut Rt,
    bound: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| getpid(rt, bound))
}

#[cfg(not(target_os = "emscripten"))]
fn trace_getppid(
    rt: &mut Rt,
    bound: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| getppid(rt, bound))
}
identity!(getuid);
identity!(geteuid);
identity!(getgid);
identity!(getegid);
#[cfg(not(target_os = "emscripten"))]
identity!(getpgrp);

fn urandom(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let length = index_i64(rt, value, "C ssize_t")?;
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "negative argument not allowed"));
    }
    let length = length as usize;
    // Straight into the result's payload with the GIL released, as CPython's `py_getrandom`
    // and `py_getentropy`: the pages of a large result are first touched off the GIL.
    bytes::from_filled(rt, length, |rt, payload| {
        let mut filled = 0;
        let done = release::syscall(rt, || fill_random(payload, &mut filled))?;
        Ok(done.map(|()| length))
    })?
    .map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))
}

/// Fills `payload[*filled..]` from the kernel's random number generator; `*filled` keeps the
/// progress across an `EINTR`, which [`release::syscall`] retries after the signal handlers.
fn fill_random(
    payload: &mut [core::mem::MaybeUninit<u8>],
    filled: &mut usize,
) -> Result<(), libc::c_int> {
    while *filled < payload.len() {
        *filled += random_chunk(&mut payload[*filled..])?;
    }
    Ok(())
}

/// One `getrandom(2)` call: the length of the prefix of `rest` it initialized.
#[cfg(target_os = "linux")]
fn random_chunk(rest: &mut [core::mem::MaybeUninit<u8>]) -> Result<usize, libc::c_int> {
    // SAFETY: `rest` is writable for its length; getrandom initializes the prefix it reports.
    release::check_size(unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) })
}

/// One `getentropy(3)` call (at most 256 bytes): the length of the prefix of `rest` it
/// initialized.
#[cfg(not(target_os = "linux"))]
fn random_chunk(rest: &mut [core::mem::MaybeUninit<u8>]) -> Result<usize, libc::c_int> {
    let count = rest.len().min(256);
    // SAFETY: `rest` is writable for at least `count` bytes; getentropy initializes all of
    // them on success.
    release::check(unsafe { libc::getentropy(rest.as_mut_ptr().cast(), count) })?;
    Ok(count)
}

fn strerror(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = fd(rt, value)?;
    // SAFETY: strerror accepts every integer errno and returns a C string.
    let message = unsafe { CStr::from_ptr(libc::strerror(number)) }.to_string_lossy();
    string::from_str(rt, &message)
}

fn cpu_count(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let configured = rt.shared().cpu_count;
    if configured > 0 {
        return Ok(Value::int(i64::from(configured)).expect("a C int fits an immediate int"));
    }
    // SAFETY: _SC_NPROCESSORS_ONLN is a defined sysconf selector.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if count < 1 {
        Ok(Value::NONE)
    } else {
        int::from_i64(rt, count as i64)
    }
}

#[cfg(not(target_os = "emscripten"))]
fn kill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = fd(rt, args[0])? as libc::pid_t;
    let signal = fd(rt, args[1])?;
    let audit_pid = int::from_i64(rt, i64::from(pid))?;
    let audit_signal = int::from_i64(rt, i64::from(signal))?;
    super::audit(rt, "os.kill", &[audit_pid, audit_signal])?;
    // SAFETY: kill consumes scalar process/signal IDs; the OS enforces permission checks.
    let result = unsafe { libc::kill(pid, signal) };
    status(rt, result, Value::NONE, Value::NONE)?;
    // A signal sent to this process runs its Python handler before `kill` returns (CPython
    // calls `PyErr_CheckSignals` here).
    // SAFETY: native calls run on their VmThread's runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()?;
    Ok(Value::NONE)
}

#[cfg(not(target_os = "emscripten"))]
fn exit(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [code] = bind(rt, "_exit", args, names, ["status"], 1, 1)?;
    let code = fd(rt, code)?;
    // SAFETY: _exit deliberately terminates this process without running Rust destructors.
    unsafe { libc::_exit(code) }
}

fn umask(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let mask = fd(rt, value)? as libc::mode_t;
    // SAFETY: umask consumes a scalar mode mask.
    let old = unsafe { libc::umask(mask) };
    int::from_i64(rt, i64::from(old))
}

/// `None`, or the `OSError` for the `errno` a call made without the GIL reported
/// ([`release::check`]); the GIL-held counterpart of `status`.
pub(super) fn released_status(
    rt: &mut Rt,
    result: Result<libc::c_int, libc::c_int>,
    filename: Value,
    filename2: Value,
) -> PyResult<Value> {
    match result {
        Ok(_) => Ok(Value::NONE),
        Err(errno) => Err(os_error(rt, errno, filename, filename2)),
    }
}

/// Clears thread-local errno before APIs where a sentinel can also indicate success.
pub(super) fn clear_errno() {
    #[cfg(target_os = "macos")]
    // SAFETY: __error returns this thread's writable errno slot.
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: __errno_location returns this thread's writable errno slot on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

fn sysconf(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let selector = if let Some(text) = Gc::<string::Str>::downcast(value) {
        SYSCONF_NAMES
            .iter()
            .find(|(name, _)| string::code_points(text).eq(name.chars().map(u32::from)))
            .map(|(_, value)| *value)
            .ok_or_else(|| rt.raise(Exc::ValueError, "unrecognized configuration name"))?
    } else if has_index(rt, value) {
        fd(rt, value)?
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            "configuration names must be strings or integers",
        ));
    };
    clear_errno();
    // SAFETY: sysconf consumes any scalar selector and reports unknown selectors via errno.
    let result = unsafe { libc::sysconf(selector) };
    if result == -1 && std::io::Error::last_os_error().raw_os_error().unwrap_or(0) != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, result as i64)
}

fn waitstatus_to_exitcode(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "waitstatus_to_exitcode", args, names, ["status"], 1, 1)?;
    let status = fd(rt, value)?;
    if libc::WIFEXITED(status) {
        return int::from_i64(rt, i64::from(libc::WEXITSTATUS(status)));
    }
    if libc::WIFSIGNALED(status) {
        return int::from_i64(rt, -i64::from(libc::WTERMSIG(status)));
    }
    let message = if libc::WIFSTOPPED(status) {
        format!(
            "process stopped by delivery of signal {}",
            libc::WSTOPSIG(status)
        )
    } else {
        format!("invalid wait status: {status}")
    };
    Err(rt.raise(Exc::ValueError, message))
}

#[cfg(not(target_os = "emscripten"))]
fn waitpid(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = fd(rt, args[0])? as libc::pid_t;
    let options = fd(rt, args[1])?;
    // PEP 475: an interrupted wait runs signal handlers (which may raise) and retries.
    let waited = if let Some(signal) = release::interrupt_signal(rt) {
        release::wait_pid_interruptible(rt, pid, options, &signal)?
    } else {
        release::syscall(rt, || {
            let mut child_status = 0;
            // SAFETY: child_status is valid writable storage; pid/options are scalar.
            let result = unsafe { libc::waitpid(pid, &raw mut child_status, options) };
            if result < 0 {
                Err(release::errno())
            } else {
                Ok((result, child_status))
            }
        })?
    };
    let (child, child_status) =
        waited.map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))?;
    let child = int::from_i64(rt, i64::from(child))?;
    let child_status = int::from_i64(rt, i64::from(child_status))?;
    tuple::from_slice(rt, &[child, child_status])
}

#[cfg(not(target_os = "emscripten"))]
fn callback_lists(rt: &mut Rt) -> Gc<tuple::Tuple> {
    // SAFETY: all native calls receive a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    Gc::<tuple::Tuple>::downcast(vm.state(&ATFORK_STATE)).expect("callback lists installed")
}

#[cfg(not(target_os = "emscripten"))]
fn register_at_fork(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let callbacks = bind(
        rt,
        "register_at_fork",
        args,
        names,
        ["before", "after_in_child", "after_in_parent"],
        0,
        0,
    )?;
    if callbacks.iter().all(|callback| callback.is_missing()) {
        return Err(rt.raise(Exc::TypeError, "At least one argument is required."));
    }
    for (index, callback) in callbacks.into_iter().enumerate() {
        if callback.is_missing() {
            continue;
        }
        if !callback.is_func() && rt.type_of(callback).slot(objects::Slot::Call).is_none() {
            let parameter = ["before", "after_in_child", "after_in_parent"][index];
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "'{parameter}' must be callable, not {}",
                    rt.type_name(callback)
                ),
            ));
        }
    }
    let lists = callback_lists(rt);
    for (index, callback) in callbacks.into_iter().enumerate() {
        if !callback.is_missing() {
            let values = Gc::<list::List>::exact(tuple::item(lists, index)).expect("callback list");
            list::append(rt, values, callback)?;
        }
    }
    Ok(Value::NONE)
}

#[cfg(not(target_os = "emscripten"))]
fn run_callbacks(rt: &mut Rt, phase: usize) -> PyResult<()> {
    let list = tuple::item(callback_lists(rt), phase);
    let callbacks = Gc::<list::List>::exact(list).expect("callback list");
    match list::len(callbacks) {
        0 => return Ok(()),
        1 => {
            // SAFETY: copy the value before invoking Python; the registry only appends
            // callbacks, so it keeps this value rooted throughout the call.
            let callback = unsafe { list::items_slice(&callbacks)[0] };
            run_fork_callback(rt, callback);
            return Ok(());
        }
        _ => {}
    }
    // Hooks may register more hooks. Snapshot the original list for this phase.
    let values = objects::typeops::sequence_tuple(rt, list)?;
    let values = Gc::<tuple::Tuple>::downcast(values).expect("callback snapshot");
    for offset in 0..tuple::len(values) {
        let index = if phase == 0 {
            tuple::len(values) - 1 - offset
        } else {
            offset
        };
        run_fork_callback(rt, tuple::item(values, index));
    }
    Ok(())
}

#[cfg(not(target_os = "emscripten"))]
fn run_fork_callback(rt: &mut Rt, callback: Value) {
    if call::call(rt, callback, &[], Value::NONE).is_err() {
        // SAFETY: rt belongs to the current VmThread; unraisable reporting consumes
        // this callback's error and does not replace the fork operation's result.
        let vm = unsafe { VmThread::from_rt(rt) };
        vm::traceback::write_unraisable(vm, callback);
    }
}

/// Runtime state a forked child must reset before its `after_in_child` hooks run
/// (`PyOS_AfterFork_Child`). The child keeps only the forking thread, which becomes its main
/// thread: `thread::after_fork_child` frees the other thread states, resets the GIL, parking
/// lot and import locks and marks the other threads' handles done; the heap, frames and
/// module state carry over unchanged. Signals tripped in the parent are dropped (`signal::after_fork_child`),
/// and open `select.kqueue` objects become closed (`select::after_fork_child`; kqueues are
/// not inherited). Python-level state (threading, logging, random) resets through
/// `register_at_fork`.
#[cfg(not(target_os = "emscripten"))]
pub fn after_fork_child(rt: &mut Rt) {
    // SAFETY: native calls run on their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    capi::before_fork_threads_reset(vm);
    crate::stdlib::thread::after_fork_child(vm);
    capi::after_fork_child(vm);
    crate::stdlib::signal::after_fork_child(vm);
    #[cfg(target_os = "macos")]
    crate::stdlib::select::after_fork_child();
}

/// `PyOS_BeforeFork`: the `os.register_at_fork(before=...)` callbacks, last registered
/// first (a failing callback is reported as unraisable), then the import lock.
#[cfg(not(target_os = "emscripten"))]
fn before_fork(rt: &mut Rt) -> PyResult<()> {
    run_callbacks(rt, 0)?;
    // SAFETY: native calls run on their VmThread's runtime.
    crate::stdlib::imp::acquire_for_fork(unsafe { VmThread::from_rt(rt) })
}

/// `PyOS_BeforeFork` for C extensions ([`before_fork`]).
#[cfg(not(target_os = "emscripten"))]
pub fn capi_before_fork(vm: &mut VmThread) -> PyResult<()> {
    before_fork(&mut vm.rt)
}

/// `PyOS_AfterFork_Parent`: releases the import lock, then the `after_in_parent` callbacks
/// in registration order.
#[cfg(not(target_os = "emscripten"))]
pub fn capi_after_fork_parent(vm: &mut VmThread) -> PyResult<()> {
    crate::stdlib::imp::release_after_fork(vm);
    run_callbacks(&mut vm.rt, 2)
}

/// `PyOS_AfterFork_Child`: the child's runtime reset ([`after_fork_child`]) and the import
/// lock, then the `after_in_child` callbacks in registration order.
#[cfg(not(target_os = "emscripten"))]
pub fn capi_after_fork_child(vm: &mut VmThread) -> PyResult<()> {
    after_fork_child(&mut vm.rt);
    crate::stdlib::remote_debugging::after_fork_child(vm);
    crate::stdlib::imp::release_after_fork(vm);
    run_callbacks(&mut vm.rt, 1)
}

/// CPython's `warn_about_fork_with_threads`: in the parent of a fork from a process running
/// several Python threads, a `DeprecationWarning` naming the parent's pid.
#[cfg(not(target_os = "emscripten"))]
fn warn_about_fork_with_threads(rt: &mut Rt, name: &str) -> PyResult<()> {
    // SAFETY: native calls run on their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm.has_other_threads() {
        return Ok(());
    }
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    let category = vm
        .rt
        .ty(objects::BuiltinType::DeprecationWarning)
        .value(&vm.rt);
    vm.warn(
        category,
        &format!(
            "This process (pid={pid}) is multi-threaded, use of {name}() may lead to deadlocks in the child."
        ),
        1,
    )
}

/// The running interpreter's configuration: isolated subinterpreters forbid fork and exec
/// (ADR 0089).
#[cfg(not(target_os = "emscripten"))]
fn interpreter_config(rt: &mut Rt) -> vm::interpreters::Config {
    // SAFETY: native module functions receive the `Rt` prefix of their `VmThread`.
    vm::interpreters::config_of(unsafe { vm::VmThread::from_rt(rt) })
}

/// Raises CPython's `RuntimeError` unless the running interpreter may `exec`.
#[cfg(not(target_os = "emscripten"))]
fn check_exec_allowed(rt: &mut Rt) -> PyResult<()> {
    if interpreter_config(rt).allow_exec {
        Ok(())
    } else {
        Err(rt.raise(
            Exc::RuntimeError,
            "exec not supported for isolated subinterpreters",
        ))
    }
}

#[cfg(not(target_os = "emscripten"))]
fn fork(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native calls run on their VmThread's runtime.
    if unsafe { VmThread::from_rt(rt) }.is_finalizing() {
        return Err(rt.raise(
            Exc::PythonFinalizationError,
            "can't fork at interpreter shutdown",
        ));
    }
    if !interpreter_config(rt).allow_fork {
        return Err(rt.raise(
            Exc::RuntimeError,
            "fork not supported for isolated subinterpreters",
        ));
    }
    super::audit(rt, "os.fork", &[])?;
    before_fork(rt)?;
    // SAFETY: this thread holds the GIL, so no other thread touches the interpreter or the
    // collector across fork; the child keeps only this thread (`after_fork_child`). Locks
    // other threads hold natively stay held in the child, the hazard the multi-threaded
    // fork warning reports, as in CPython. The user hooks run before/after the syscall.
    let pid = unsafe { libc::fork() };
    let saved_errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    if pid == 0 {
        after_fork_child(rt);
        // SAFETY: native calls run on their VmThread's runtime.
        crate::stdlib::remote_debugging::after_fork_child(unsafe { VmThread::from_rt(rt) });
    }
    // SAFETY: native calls run on their VmThread's runtime.
    crate::stdlib::imp::release_after_fork(unsafe { VmThread::from_rt(rt) });
    run_callbacks(rt, if pid == 0 { 1 } else { 2 })?;
    if pid > 0 {
        warn_about_fork_with_threads(rt, "fork")?;
    }
    if pid < 0 {
        Err(os_error(rt, saved_errno, Value::NONE, Value::NONE))
    } else {
        int::from_i64(rt, i64::from(pid))
    }
}

#[cfg(not(target_os = "emscripten"))]
fn forkpty(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native calls run on their VmThread's runtime.
    if unsafe { VmThread::from_rt(rt) }.is_finalizing() {
        return Err(rt.raise(
            Exc::PythonFinalizationError,
            "can't fork at interpreter shutdown",
        ));
    }
    super::audit(rt, "os.forkpty", &[])?;
    before_fork(rt)?;
    let mut master = -1;
    // SAFETY: as in `fork` (this thread holds the GIL; the child keeps only it). The output
    // is writable, and null optional arguments request the default PTY configuration.
    let pid = unsafe {
        libc::forkpty(
            &raw mut master,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    };
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    if pid == 0 {
        after_fork_child(rt);
        // SAFETY: native calls run on their VmThread's runtime.
        crate::stdlib::remote_debugging::after_fork_child(unsafe { VmThread::from_rt(rt) });
    }
    // SAFETY: native calls run on their VmThread's runtime.
    crate::stdlib::imp::release_after_fork(unsafe { VmThread::from_rt(rt) });
    run_callbacks(rt, if pid == 0 { 1 } else { 2 })?;
    if pid > 0 {
        warn_about_fork_with_threads(rt, "forkpty")?;
    }
    if pid < 0 {
        return Err(os_error(rt, errno, Value::NONE, Value::NONE));
    }
    if pid > 0 {
        // The parent's master end is non-inheritable, as CPython makes it (PEP 446).
        super::fd::set_cloexec(rt, master)?;
    }
    let pid = int::from_i64(rt, i64::from(pid))?;
    let master = int::from_i64(rt, i64::from(master))?;
    tuple::from_slice(rt, &[pid, master])
}

/// Converts an execution argument sequence while retaining every native C string.
#[cfg(not(target_os = "emscripten"))]
pub(super) fn argv(rt: &mut Rt, value: Value, function: &str) -> PyResult<Vec<CString>> {
    if Gc::<tuple::Tuple>::downcast(value).is_none() && Gc::<list::List>::downcast(value).is_none()
    {
        let message = if function.starts_with("posix_spawn") {
            format!("{function}: argv must be a tuple or list")
        } else {
            format!("{function}() arg 2 must be a tuple or list")
        };
        return Err(rt.raise(Exc::TypeError, message));
    }
    let sequence = objects::typeops::sequence_tuple(rt, value)?;
    let sequence = Gc::<tuple::Tuple>::downcast(sequence).expect("tuple");
    if tuple::len(sequence) == 0 {
        let message = if function.starts_with("posix_spawn") {
            format!("{function}: argv must not be empty")
        } else {
            format!("{function}() arg 2 must not be empty")
        };
        return Err(rt.raise(Exc::ValueError, message));
    }
    let mut result = Vec::with_capacity(tuple::len(sequence));
    for index in 0..tuple::len(sequence) {
        // `PyUnicode_FSConverter`, whose NUL check says "embedded null byte" for str too.
        let value = crate::stdlib::posix::fd::fs_path(rt, tuple::item(sequence, index))?;
        if index == 0 && value.as_bytes().is_empty() {
            return Err(rt.raise(
                Exc::ValueError,
                format!("{function}: argv first element cannot be empty"),
            ));
        }
        result.push(value);
    }
    Ok(result)
}

/// Runs `do_exec` after switching to `private_cwd` (if present and `executable` looks
/// executable), restoring the process cwd if `exec` fails so failed `exec` calls never alter
/// process state (ADR 0207).
#[cfg(not(target_os = "emscripten"))]
unsafe fn exec_with_private_cwd(
    private_cwd: Option<&CStr>,
    executable: Option<&CStr>,
    do_exec: impl FnOnce(),
) -> i32 {
    let can_switch = private_cwd.is_some()
        && executable.is_none_or(|path| {
            let mut st = core::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `path` is NUL-terminated and `st` is writable.
            unsafe {
                libc::stat(path.as_ptr(), st.as_mut_ptr()) == 0
                    && (st.assume_init().st_mode & libc::S_IFMT) == libc::S_IFREG
                    && libc::access(path.as_ptr(), libc::X_OK) == 0
            }
        });
    let saved_cwd = if can_switch {
        // SAFETY: static NUL-terminated path.
        let fd = unsafe {
            libc::open(
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            if let Some(dir) = private_cwd {
                // SAFETY: `dir` is NUL-terminated.
                let _ = unsafe { libc::chdir(dir.as_ptr()) };
            }
        }
        fd
    } else {
        -1
    };
    do_exec();
    let err = release::errno();
    if saved_cwd >= 0 {
        // SAFETY: `saved_cwd` was opened above and restores the previous process cwd.
        unsafe {
            let _ = libc::fchdir(saved_cwd);
            libc::close(saved_cwd);
        }
    }
    err
}

#[cfg(not(target_os = "emscripten"))]
fn execv(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = path(rt, args[0], "execv", PathKind::Plain)?;
    check_exec_allowed(rt)?;
    let arguments = argv(rt, args[1], "execv")?;
    super::audit(rt, "os.exec", &[value.value, args[1], Value::NONE])?;
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD).into_owned();
    let private_cwd = private_cwd_cstring(rt);
    let private_env = private_env_cstrings(rt);
    let mut pointers: Vec<_> = arguments.iter().map(|value| value.as_ptr()).collect();
    pointers.push(core::ptr::null());
    let env_pointers: Option<Vec<_>> = private_env.as_ref().map(|vars| {
        let mut ptrs: Vec<_> = vars.iter().map(|value| value.as_ptr()).collect();
        ptrs.push(core::ptr::null());
        ptrs
    });
    // SAFETY: all argv/env pointers and path point to live terminated strings; arrays end in null.
    let err = unsafe {
        exec_with_private_cwd(private_cwd.as_deref(), Some(&resolved), || {
            if let Some(envp) = &env_pointers {
                libc::execve(resolved.as_ptr(), pointers.as_ptr(), envp.as_ptr());
            } else {
                libc::execv(resolved.as_ptr(), pointers.as_ptr());
            }
        })
    };
    Err(os_error(rt, err, Value::NONE, Value::NONE))
}

#[cfg(not(target_os = "emscripten"))]
fn execve(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, arguments, environment] =
        bind(rt, "execve", args, names, ["path", "argv", "env"], 3, 3)?;
    #[cfg(target_os = "linux")]
    let source = path_or_fd(rt, value, "execve")?;
    #[cfg(not(target_os = "linux"))]
    let source = PathOrFd::Path(path(rt, value, "execve", PathKind::Plain)?);
    check_exec_allowed(rt)?;
    let original_arguments = arguments;
    let arguments = argv(rt, arguments, "execve")?;
    let variables = environment_argv(rt, environment, "execve")?;
    let audit_path = match &source {
        PathOrFd::Path(value) => value.value,
        PathOrFd::Descriptor(_, value) => *value,
    };
    super::audit(
        rt,
        "os.exec",
        &[audit_path, original_arguments, environment],
    )?;
    let resolved = match &source {
        PathOrFd::Path(value) => Some(resolve_at(rt, &value.c, libc::AT_FDCWD).into_owned()),
        PathOrFd::Descriptor(..) => None,
    };
    let private_cwd = private_cwd_cstring(rt);
    let mut pointers: Vec<_> = arguments.iter().map(|value| value.as_ptr()).collect();
    pointers.push(core::ptr::null());
    let mut environment: Vec<_> = variables.iter().map(|value| value.as_ptr()).collect();
    environment.push(core::ptr::null());
    let filename = match &source {
        PathOrFd::Path(value) => value.value,
        PathOrFd::Descriptor(_, value) => *value,
    };
    // SAFETY: both arrays are null-terminated and retain every C string until exec returns.
    let err = unsafe {
        exec_with_private_cwd(private_cwd.as_deref(), resolved.as_deref(), || match source {
            PathOrFd::Path(_) => {
                libc::execve(
                    resolved.as_deref().expect("resolved path").as_ptr(),
                    pointers.as_ptr(),
                    environment.as_ptr(),
                );
            }
            #[cfg(target_os = "linux")]
            PathOrFd::Descriptor(descriptor, _) => {
                libc::fexecve(descriptor, pointers.as_ptr(), environment.as_ptr());
            }
            #[cfg(not(target_os = "linux"))]
            PathOrFd::Descriptor(_, _) => unreachable!("descriptor execution is Linux-only"),
        })
    };
    Err(os_error(rt, err, filename, Value::NONE))
}

/// Converts an execution environment into owned, validated `key=value` strings.
#[cfg(not(target_os = "emscripten"))]
pub(super) fn environment_argv(
    rt: &mut Rt,
    environment: Value,
    function: &str,
) -> PyResult<Vec<CString>> {
    // CPython's `parse_envlist`: a mapping (`__getitem__`), whose `keys()` and `values()` are
    // taken whole before any item is converted (a key's `__fspath__` may mutate them).
    let getitem = intern::intern_static(rt, "__getitem__")?;
    if objects::attribute::getattr_opt(rt, environment, getitem)?.is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}: environment must be a mapping object"),
        ));
    }
    let keys = mapping_view(rt, environment, "keys")?;
    let values = mapping_view(rt, environment, "values")?;
    let mut variables = Vec::new();
    for index in 0..tuple::len(keys) {
        let Some(value) = tuple::item_at(values, index) else {
            return Err(rt.raise(Exc::IndexError, "list index out of range"));
        };
        // `PyUnicode_FSConverter` for both.
        let key = crate::stdlib::posix::fd::fs_path(rt, tuple::item(keys, index))?;
        let content = crate::stdlib::posix::fd::fs_path(rt, value)?;
        // A leading '=' is part of the name (`strchr(key + 1, '=')`).
        if key.as_bytes().is_empty() || key.as_bytes()[1..].contains(&b'=') {
            return Err(rt.raise(Exc::ValueError, "illegal environment variable name"));
        }
        let mut entry = key.into_bytes();
        entry.push(b'=');
        entry.extend_from_slice(content.as_bytes());
        variables.push(CString::new(entry).expect("validated environment"));
    }
    Ok(variables)
}

/// `list(mapping.<method>())` as a tuple (`PyMapping_Keys`/`PyMapping_Values`).
#[cfg(not(target_os = "emscripten"))]
fn mapping_view(rt: &mut Rt, mapping: Value, method: &'static str) -> PyResult<Gc<tuple::Tuple>> {
    let name = intern::intern_static(rt, method)?;
    let bound = objects::attribute::getattr(rt, mapping, name)?;
    let view = call::call(rt, bound, &[], Value::NONE)?;
    let items = objects::typeops::sequence_tuple(rt, view)?;
    Ok(Gc::<tuple::Tuple>::downcast(items).expect("tuple"))
}

macro_rules! wait_flag {
    ($name:ident, $operation:ident) => {
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            let [value] = bind(rt, stringify!($operation), args, names, ["status"], 1, 1)?;
            let status = fd(rt, value)?;
            Ok(boolean(libc::$operation(status)))
        }
    };
}
wait_flag!(wifexited, WIFEXITED);
wait_flag!(wifsignaled, WIFSIGNALED);
wait_flag!(wifstopped, WIFSTOPPED);
wait_flag!(wifcontinued, WIFCONTINUED);
wait_flag!(wcoredump, WCOREDUMP);

macro_rules! wait_value {
    ($name:ident, $operation:ident) => {
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            let [value] = bind(rt, stringify!($operation), args, names, ["status"], 1, 1)?;
            let status = fd(rt, value)?;
            int::from_i64(rt, i64::from(libc::$operation(status)))
        }
    };
}
wait_value!(wexitstatus, WEXITSTATUS);
wait_value!(wtermsig, WTERMSIG);
wait_value!(wstopsig, WSTOPSIG);

static METHODS: &[MethodDef] = &[
    MethodDef::method("open", NativeFn::Keywords(open)),
    MethodDef::method("close", NativeFn::Keywords(close)),
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: read,
        },
    ),
    MethodDef::method(
        "write",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: write,
        },
    ),
    MethodDef::method(
        "lseek",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: lseek,
        },
    ),
    MethodDef::method("fsync", NativeFn::Keywords(fsync)),
    MethodDef::method("dup", NativeFn::OneArg(dup)),
    MethodDef::method("dup2", NativeFn::Keywords(dup2)),
    MethodDef::method("pipe", NativeFn::NoArgs(pipe)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("openpty", NativeFn::NoArgs(openpty)),
    MethodDef::method("isatty", NativeFn::OneArg(isatty)),
    MethodDef::method(
        "ftruncate",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: ftruncate,
        },
    ),
    MethodDef::method("truncate", NativeFn::Keywords(truncate)),
    MethodDef::method("get_inheritable", NativeFn::OneArg(get_inheritable)),
    MethodDef::method(
        "set_inheritable",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: set_inheritable,
        },
    ),
    MethodDef::method("get_blocking", NativeFn::OneArg(get_blocking)),
    MethodDef::method(
        "set_blocking",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: set_blocking,
        },
    ),
    MethodDef::method("getpid", NativeFn::NoArgs(getpid)).with_trace(trace_getpid),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("getppid", NativeFn::NoArgs(getppid)).with_trace(trace_getppid),
    MethodDef::method("getuid", NativeFn::NoArgs(getuid)),
    MethodDef::method("geteuid", NativeFn::NoArgs(geteuid)),
    MethodDef::method("getgid", NativeFn::NoArgs(getgid)),
    MethodDef::method("getegid", NativeFn::NoArgs(getegid)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("getpgrp", NativeFn::NoArgs(getpgrp)),
    MethodDef::method("urandom", NativeFn::OneArg(urandom)),
    MethodDef::method("strerror", NativeFn::OneArg(strerror)),
    MethodDef::method("cpu_count", NativeFn::NoArgs(cpu_count)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "kill",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: kill,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("_exit", NativeFn::Keywords(exit)),
    MethodDef::method("umask", NativeFn::OneArg(umask)),
    MethodDef::method("sysconf", NativeFn::OneArg(sysconf)),
    MethodDef::method(
        "waitstatus_to_exitcode",
        NativeFn::Keywords(waitstatus_to_exitcode),
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "waitpid",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: waitpid,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("fork", NativeFn::NoArgs(fork)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("forkpty", NativeFn::NoArgs(forkpty)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("register_at_fork", NativeFn::Keywords(register_at_fork)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "execv",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: execv,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("execve", NativeFn::Keywords(execve)),
    MethodDef::method("WIFEXITED", NativeFn::Keywords(wifexited)),
    MethodDef::method("WIFSIGNALED", NativeFn::Keywords(wifsignaled)),
    MethodDef::method("WIFSTOPPED", NativeFn::Keywords(wifstopped)),
    MethodDef::method("WIFCONTINUED", NativeFn::Keywords(wifcontinued)),
    MethodDef::method("WCOREDUMP", NativeFn::Keywords(wcoredump)),
    MethodDef::method("WEXITSTATUS", NativeFn::Keywords(wexitstatus)),
    MethodDef::method("WTERMSIG", NativeFn::Keywords(wtermsig)),
    MethodDef::method("WSTOPSIG", NativeFn::Keywords(wstopsig)),
];

static SYSCONF_NAMES: &[(&str, i32)] = super::platform::SYSCONF_NAMES;
