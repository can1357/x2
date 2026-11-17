//! File descriptors, process identities, process replacement and interpreter-safe fork.

use super::*;
use vm::StateKey;

/// Root of the private per-interpreter POSIX at-fork callback lists.
pub static ATFORK_STATE: StateKey = StateKey::new("posix.atfork");

/// Installs descriptor and process services and private at-fork state.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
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
    let mut buffer = Vec::<u8>::new();
    buffer
        .try_reserve_exact(length)
        .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    let count = super::fd::read_uninit(descriptor, &mut buffer.spare_capacity_mut()[..length])
        .map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))?;
    // SAFETY: read_uninit initialized exactly this prefix of the reserved capacity.
    unsafe {
        buffer.set_len(count);
    }
    bytes::from_bytes(rt, &buffer)
}

fn write(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = fd(rt, args[0])?;
    let result = write_buffer(rt, args[1], |data| super::fd::write(descriptor, data))?;
    match result {
        Ok(count) => int::from_i64(rt, count as i64),
        Err(errno) => Err(os_error(rt, errno, Value::NONE, Value::NONE)),
    }
}

fn write_buffer<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&[u8]) -> R) -> PyResult<R> {
    objects::buffer::with_bytes(rt, value, body)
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
    let descriptor = fd(rt, value)?;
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
        PathOrFd::Descriptor(descriptor, value) => {
            if *descriptor == -1 {
                *value
            } else {
                int::from_i64(rt, i64::from(*descriptor))?
            }
        }
        PathOrFd::Path(value) => value.value,
    };
    let audit_length = int::from_i64(rt, length)?;
    super::audit(rt, "os.truncate", &[audit_path, audit_length])?;
    match source {
        PathOrFd::Descriptor(descriptor, value) => {
            // SAFETY: ftruncate consumes scalar arguments; the absent-fd sentinel
            // follows CPython's null pathname route and is rejected by Darwin.
            let result = unsafe {
                if descriptor == -1 {
                    libc::truncate(core::ptr::null(), length)
                } else {
                    libc::ftruncate(descriptor, length)
                }
            };
            status(rt, result, value, Value::NONE)
        }
        PathOrFd::Path(value) => {
            // SAFETY: the pathname is terminated and length is a scalar.
            let result = unsafe { libc::truncate(value.c.as_ptr(), length) };
            status(rt, result, value.value, Value::NONE)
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
    // SAFETY: dup2 consumes two descriptors and validates them.
    let result = unsafe { libc::dup2(source, target) };
    if result < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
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
identity!(getppid);
identity!(getuid);
identity!(geteuid);
identity!(getgid);
identity!(getegid);
identity!(getpgrp);

fn urandom(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let length = index_i64(rt, value, "C ssize_t")?;
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "negative argument not allowed"));
    }
    let length = length as usize;
    let mut buffer = Vec::<u8>::new();
    buffer
        .try_reserve_exact(length)
        .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    let mut initialized = 0;
    while initialized < length {
        let count = (length - initialized).min(256);
        // SAFETY: the reserved buffer has count writable bytes at this offset.
        // getentropy accepts at most 256 bytes and initializes them all on success.
        let result =
            unsafe { libc::getentropy(buffer.as_mut_ptr().add(initialized).cast(), count) };
        if result == 0 {
            initialized += count;
        } else {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno != libc::EINTR {
                return Err(os_error(rt, errno, Value::NONE, Value::NONE));
            }
        }
    }
    // SAFETY: every byte in the reserved prefix was initialized by successful getentropy calls.
    unsafe {
        buffer.set_len(length);
    }
    bytes::from_bytes(rt, &buffer)
}

fn strerror(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = fd(rt, value)?;
    // SAFETY: strerror accepts every integer errno and returns a C string.
    let message = unsafe { CStr::from_ptr(libc::strerror(number)) }.to_string_lossy();
    string::from_str(rt, &message)
}

fn cpu_count(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: _SC_NPROCESSORS_ONLN is a defined sysconf selector.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if count < 1 {
        Ok(Value::NONE)
    } else {
        int::from_i64(rt, count as i64)
    }
}

fn kill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = fd(rt, args[0])? as libc::pid_t;
    let signal = fd(rt, args[1])?;
    let audit_pid = int::from_i64(rt, i64::from(pid))?;
    let audit_signal = int::from_i64(rt, i64::from(signal))?;
    super::audit(rt, "os.kill", &[audit_pid, audit_signal])?;
    // SAFETY: kill consumes scalar process/signal IDs; the OS enforces permission checks.
    let result = unsafe { libc::kill(pid, signal) };
    status(rt, result, Value::NONE, Value::NONE)
}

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

fn waitpid(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = fd(rt, args[0])? as libc::pid_t;
    let options = fd(rt, args[1])?;
    let mut child_status = 0;
    loop {
        // SAFETY: child_status is valid writable storage; pid/options are scalar.
        let result = unsafe { libc::waitpid(pid, &raw mut child_status, options) };
        if result >= 0 {
            let pid = int::from_i64(rt, i64::from(result))?;
            let status = int::from_i64(rt, i64::from(child_status))?;
            return tuple::from_slice(rt, &[pid, status]);
        }
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if errno != libc::EINTR {
            return Err(os_error(rt, errno, Value::NONE, Value::NONE));
        }
        // PEP 475: run signal handlers (which may raise) before retrying.
        // SAFETY: native calls run on their VmThread's runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
    }
}

fn callback_lists(rt: &mut Rt) -> Gc<tuple::Tuple> {
    // SAFETY: all native calls receive a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    Gc::<tuple::Tuple>::downcast(vm.state(&ATFORK_STATE)).expect("callback lists installed")
}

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

fn run_callbacks(rt: &mut Rt, phase: usize) -> PyResult<()> {
    let lists = callback_lists(rt);
    let values = objects::typeops::sequence_tuple(rt, tuple::item(lists, phase))?;
    let values = Gc::<tuple::Tuple>::downcast(values).expect("callback snapshot");
    for offset in 0..tuple::len(values) {
        let index = if phase == 0 {
            tuple::len(values) - 1 - offset
        } else {
            offset
        };
        let callback = tuple::item(values, index);
        if call::call(rt, callback, &[], Value::NONE).is_err() {
            // SAFETY: rt belongs to the current VmThread; unraisable reporting consumes
            // this callback's error and does not replace the fork operation's result.
            let vm = unsafe { VmThread::from_rt(rt) };
            vm::traceback::write_unraisable(vm, callback);
        }
    }
    Ok(())
}

/// Runtime state a forked child must reset before its `after_in_child` hooks run
/// (`PyOS_AfterFork_Child`). The interpreter has one mutator, so the child is an exact copy
/// of the running thread: the heap, the collector, frames and module state carry over
/// unchanged. Only signals tripped in the parent are dropped (`signal::after_fork_child`),
/// and open `select.kqueue` objects become closed (`select::after_fork_child`; kqueues are
/// not inherited). Python-level state (threading, logging, random) resets through
/// `register_at_fork`.
pub fn after_fork_child(rt: &mut Rt) {
    // SAFETY: native calls run on their VmThread's runtime.
    crate::stdlib::signal::after_fork_child(unsafe { VmThread::from_rt(rt) });
    #[cfg(target_os = "macos")]
    crate::stdlib::select::after_fork_child();
}

/// `PyOS_BeforeFork`: the `os.register_at_fork(before=...)` callbacks, last registered
/// first (a failing callback is reported as unraisable).
pub fn capi_before_fork(vm: &mut VmThread) -> PyResult<()> {
    run_callbacks(&mut vm.rt, 0)
}

/// `PyOS_AfterFork_Parent`: the `after_in_parent` callbacks, in registration order.
pub fn capi_after_fork_parent(vm: &mut VmThread) -> PyResult<()> {
    run_callbacks(&mut vm.rt, 2)
}

/// `PyOS_AfterFork_Child`: the child's runtime reset ([`after_fork_child`]), then the
/// `after_in_child` callbacks in registration order.
pub fn capi_after_fork_child(vm: &mut VmThread) -> PyResult<()> {
    after_fork_child(&mut vm.rt);
    run_callbacks(&mut vm.rt, 1)
}

fn fork(rt: &mut Rt, _: Value) -> PyResult<Value> {
    super::audit(rt, "os.fork", &[])?;
    run_callbacks(rt, 0)?;
    // SAFETY: the interpreter and collector are single-threaded; no native lock is held
    // across fork. The user hooks run before/after the syscall, never inside libc.
    let pid = unsafe { libc::fork() };
    let saved_errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    if pid == 0 {
        after_fork_child(rt);
    }
    run_callbacks(rt, if pid == 0 { 1 } else { 2 })?;
    if pid < 0 {
        Err(os_error(rt, saved_errno, Value::NONE, Value::NONE))
    } else {
        int::from_i64(rt, i64::from(pid))
    }
}

fn forkpty(rt: &mut Rt, _: Value) -> PyResult<Value> {
    super::audit(rt, "os.forkpty", &[])?;
    run_callbacks(rt, 0)?;
    let mut master = -1;
    // SAFETY: the interpreter is single-threaded with no native lock held. The output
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
    }
    run_callbacks(rt, if pid == 0 { 1 } else { 2 })?;
    if pid < 0 {
        return Err(os_error(rt, errno, Value::NONE, Value::NONE));
    }
    let pid = int::from_i64(rt, i64::from(pid))?;
    let master = int::from_i64(rt, i64::from(master))?;
    tuple::from_slice(rt, &[pid, master])
}

/// Converts an execution argument sequence while retaining every native C string.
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
        let value = fspath_value(rt, tuple::item(sequence, index))?;
        let value = path(rt, value, function, PathKind::Plain)?;
        if index == 0 && value.c.as_bytes().is_empty() {
            return Err(rt.raise(
                Exc::ValueError,
                format!("{function}: argv first element cannot be empty"),
            ));
        }
        result.push(value.c);
    }
    Ok(result)
}

fn execv(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = path(rt, args[0], "execv", PathKind::Plain)?;
    let arguments = argv(rt, args[1], "execv")?;
    super::audit(rt, "os.exec", &[value.value, args[1], Value::NONE])?;
    let mut pointers: Vec<_> = arguments.iter().map(|value| value.as_ptr()).collect();
    pointers.push(core::ptr::null());
    // SAFETY: all argv pointers and path point to live terminated strings; argv ends in null.
    unsafe {
        libc::execv(value.c.as_ptr(), pointers.as_ptr());
    }
    Err(last_error(rt, Value::NONE, Value::NONE))
}

fn execve(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, arguments, environment] =
        bind(rt, "execve", args, names, ["path", "argv", "env"], 3, 3)?;
    #[cfg(target_os = "linux")]
    let source = path_or_fd(rt, value, "execve")?;
    #[cfg(not(target_os = "linux"))]
    let source = PathOrFd::Path(path(rt, value, "execve", PathKind::Plain)?);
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
    let mut pointers: Vec<_> = arguments.iter().map(|value| value.as_ptr()).collect();
    pointers.push(core::ptr::null());
    let mut environment: Vec<_> = variables.iter().map(|value| value.as_ptr()).collect();
    environment.push(core::ptr::null());
    let filename = match &source {
        PathOrFd::Path(value) => value.value,
        PathOrFd::Descriptor(_, value) => *value,
    };
    // SAFETY: both arrays are null-terminated and retain every C string until exec
    // returns. A null pathname is the path converter's reserved -1 sentinel.
    unsafe {
        match source {
            PathOrFd::Path(value) => {
                libc::execve(value.c.as_ptr(), pointers.as_ptr(), environment.as_ptr());
            }
            #[cfg(target_os = "linux")]
            PathOrFd::Descriptor(descriptor, _) => {
                if descriptor == -1 {
                    libc::execve(core::ptr::null(), pointers.as_ptr(), environment.as_ptr());
                } else {
                    libc::fexecve(descriptor, pointers.as_ptr(), environment.as_ptr());
                }
            }
            #[cfg(not(target_os = "linux"))]
            PathOrFd::Descriptor(_, _) => unreachable!("descriptor execution is Linux-only"),
        }
    }
    Err(last_error(rt, filename, Value::NONE))
}

/// Converts an execution environment into owned, validated `key=value` strings.
pub(super) fn environment_argv(
    rt: &mut Rt,
    environment: Value,
    function: &str,
) -> PyResult<Vec<CString>> {
    let items_name = intern::intern_static(rt, "items")?;
    let items = objects::attribute::getattr_opt(rt, environment, items_name)?;
    let Some(items) = items else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}: environment must be a mapping object"),
        ));
    };
    let items = call::call(rt, items, &[], Value::NONE)?;
    let iterator = objects::container::iter(rt, items)?;
    let mut variables = Vec::new();
    while let Some(pair) = objects::container::next(rt, iterator)? {
        let pair = objects::typeops::sequence_tuple(rt, pair)?;
        let pair = Gc::<tuple::Tuple>::downcast(pair).expect("tuple");
        if tuple::len(pair) != 2 {
            return Err(rt.raise(Exc::TypeError, "environment item must be a pair"));
        }
        let key = fspath_value(rt, tuple::item(pair, 0))?;
        let key = path(rt, key, function, PathKind::Plain)?;
        let content = fspath_value(rt, tuple::item(pair, 1))?;
        let content = path(rt, content, function, PathKind::Plain)?;
        if key.c.as_bytes().is_empty() || key.c.as_bytes().contains(&b'=') {
            return Err(rt.raise(Exc::ValueError, "illegal environment variable name"));
        }
        let mut entry = key.c.into_bytes();
        entry.push(b'=');
        entry.extend_from_slice(content.c.as_bytes());
        variables.push(CString::new(entry).expect("validated environment"));
    }
    Ok(variables)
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
    MethodDef::method("getpid", NativeFn::NoArgs(getpid)),
    MethodDef::method("getppid", NativeFn::NoArgs(getppid)),
    MethodDef::method("getuid", NativeFn::NoArgs(getuid)),
    MethodDef::method("geteuid", NativeFn::NoArgs(geteuid)),
    MethodDef::method("getgid", NativeFn::NoArgs(getgid)),
    MethodDef::method("getegid", NativeFn::NoArgs(getegid)),
    MethodDef::method("getpgrp", NativeFn::NoArgs(getpgrp)),
    MethodDef::method("urandom", NativeFn::OneArg(urandom)),
    MethodDef::method("strerror", NativeFn::OneArg(strerror)),
    MethodDef::method("cpu_count", NativeFn::NoArgs(cpu_count)),
    MethodDef::method(
        "kill",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: kill,
        },
    ),
    MethodDef::method("_exit", NativeFn::Keywords(exit)),
    MethodDef::method("umask", NativeFn::OneArg(umask)),
    MethodDef::method("sysconf", NativeFn::OneArg(sysconf)),
    MethodDef::method(
        "waitstatus_to_exitcode",
        NativeFn::Keywords(waitstatus_to_exitcode),
    ),
    MethodDef::method(
        "waitpid",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: waitpid,
        },
    ),
    MethodDef::method("fork", NativeFn::NoArgs(fork)),
    MethodDef::method("forkpty", NativeFn::NoArgs(forkpty)),
    MethodDef::method("register_at_fork", NativeFn::Keywords(register_at_fork)),
    MethodDef::method(
        "execv",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: execv,
        },
    ),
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
