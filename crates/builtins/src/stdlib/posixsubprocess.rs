//! `_posixsubprocess`: `fork_exec`, the fork-and-exec primitive of `subprocess` (CPython's
//! `Modules/_posixsubprocess.c`).
//!
//! Everything the child needs (argument, executable and environment arrays, the working
//! directory, descriptor lists, group ids) is converted in the parent; between `fork` and
//! `exec` the child only makes async-signal-safe system calls on that prepared data, unless a
//! `preexec_fn` asks to run Python there (as CPython allows in the main interpreter). Exec
//! failures travel back through `errpipe_write` in CPython's format,
//! `ExceptionName:hex-errno:detail`, which `subprocess.py` decodes.

use core::ffi::{c_char, c_int};
use core::ptr;
use std::ffi::CString;

use abi::{Value, rooted};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, TypeFlags, bytes, call, container, int,
    list, number, string, tuple, typeops,
};
use vm::VmThread;

use super::clinic::{self, argument_type, internal};
use super::posix::fd::fs_path;

const MODULE_DOC: &str = "A POSIX helper for the subprocess module.";

static FORK_EXEC: MethodDef = MethodDef::method("fork_exec", NativeFn::Keywords(fork_exec));
static NODE_SPAWN: MethodDef = MethodDef::method("_node_spawn", NativeFn::Keywords(node_spawn));

/// Creates `_posixsubprocess`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_posixsubprocess")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    crate::module::native(&mut vm.rt, module, &FORK_EXEC)?;
    crate::module::native(&mut vm.rt, module, &NODE_SPAWN)?;
    Ok(module)
}

/// `NGROUPS_MAX`, CPython's `MAX_GROUPS` bound on `extra_groups`.
#[cfg(target_os = "macos")]
const MAX_GROUPS: usize = 16;
/// `NGROUPS_MAX`, CPython's `MAX_GROUPS` bound on `extra_groups`.
#[cfg(not(target_os = "macos"))]
const MAX_GROUPS: usize = 65536;

/// Number of arguments `fork_exec` takes, all positional.
const ARGUMENTS: usize = 22;

/// The calling thread's `errno`.
fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// True for `int` and its subclasses (`PyLong_Check`).
fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// CPython's `_Py_Uid_Converter`/`_Py_Gid_Converter` (`what` is `uid` or `gid`): `-1` is
/// the all-ones id, any other negative value or a positive value that does not fit is an
/// `OverflowError` with CPython's (quirky) wording.
pub(crate) fn id_converter(rt: &mut Rt, value: Value, what: &str) -> PyResult<u32> {
    if !value.is_int_or_bool() && rt.type_of(value).slot(Slot::Index).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{what} should be integer, not {}", rt.type_name(value)),
        ));
    }
    let index = number::index(rt, value)?;
    let underflow =
        |rt: &mut Rt| rt.raise(Exc::OverflowError, format!("{what} is less than minimum"));
    match int::to_i64(index) {
        Some(-1) => Ok(u32::MAX),
        // A long that does not fit the id type is reported as an underflow, as in CPython.
        Some(result) => u32::try_from(result).map_err(|_| underflow(rt)),
        None if int::is_negative(index) => Err(underflow(rt)),
        None => Err(rt.raise(
            Exc::OverflowError,
            format!("{what} is greater than maximum"),
        )),
    }
}

/// The id as Python reports it (`_PyLong_FromUid`): the all-ones id is `-1`.
pub(crate) fn id_value(rt: &mut Rt, id: u32) -> PyResult<Value> {
    if id == u32::MAX {
        int::from_i64(rt, -1)
    } else {
        int::from_i64(rt, i64::from(id))
    }
}

/// CPython's `_PySequence_BytesToCharpArray`: a sized sequence of `bytes`.
fn byte_strings(rt: &mut Rt, sequence: Value) -> PyResult<Vec<CString>> {
    let count = container::len(rt, sequence)?;
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let key = int::from_i64(rt, index as i64)?;
        let item = container::getitem(rt, sequence, key)?;
        if !rt.has_type_flags(item, TypeFlags::BYTES_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                format!("expected bytes, {} found", rt.type_name(item)),
            ));
        }
        let data = bytes::as_vec(item).ok_or_else(|| internal(rt, "bytes item"))?;
        // `PyBytes_AsStringAndSize(item, &data, NULL)` rejects an embedded NUL.
        let data =
            CString::new(data).map_err(|_| rt.raise(Exc::ValueError, "embedded null byte"))?;
        result.push(data);
    }
    Ok(result)
}

/// `PySequence_Fast(args, "argv must be a tuple")`, each item through the FS converter.
fn arguments(rt: &mut Rt, value: Value) -> PyResult<Vec<CString>> {
    let ty = rt.type_of(value);
    let sequence = rt.has_type_flags(value, TypeFlags::TUPLE_SUBCLASS)
        || rt.has_type_flags(value, TypeFlags::LIST_SUBCLASS);
    if !sequence && ty.slot(Slot::Iter).is_none() && ty.slot(Slot::GetItem).is_none() {
        return Err(rt.raise(Exc::TypeError, "argv must be a tuple"));
    }
    let snapshot = typeops::sequence_tuple(rt, value)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, snapshot);
        let items =
            Gc::<tuple::Tuple>::downcast(roots[0]).ok_or_else(|| internal(rt, "argument tuple"))?;
        let mut result = Vec::with_capacity(tuple::len(items));
        for index in 0..tuple::len(items) {
            result.push(fs_path(rt, tuple::item(items, index))?);
        }
        Ok(result)
    })
}

/// `_sanity_check_python_fd_sequence`: ints in `0..=INT_MAX`, strictly increasing.
fn fds_to_keep(rt: &mut Rt, value: Value) -> PyResult<Vec<c_int>> {
    let items = Gc::<tuple::Tuple>::downcast(value).ok_or_else(|| internal(rt, "pass_fds"))?;
    let mut result = Vec::with_capacity(tuple::len(items));
    let mut previous = -1_i64;
    for index in 0..tuple::len(items) {
        let item = tuple::item(items, index);
        let fd = is_int(rt, item)
            .then(|| int::to_i64(item))
            .flatten()
            .filter(|&fd| fd >= 0 && fd > previous && fd <= i64::from(c_int::MAX));
        let Some(fd) = fd else {
            return Err(rt.raise(Exc::ValueError, "bad value(s) in fds_to_keep"));
        };
        previous = fd;
        result.push(fd as c_int);
    }
    Ok(result)
}

/// The `extra_groups` list (`setgroups` input).
fn extra_groups(rt: &mut Rt, value: Value) -> PyResult<Vec<libc::gid_t>> {
    if !rt.has_type_flags(value, TypeFlags::LIST_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "setgroups argument must be a list"));
    }
    let items = Gc::<list::List>::downcast(value).ok_or_else(|| internal(rt, "extra_groups"))?;
    let count = list::len(items);
    if count > MAX_GROUPS {
        return Err(rt.raise(Exc::ValueError, "too many extra_groups"));
    }
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let key = int::from_i64(rt, index as i64)?;
        let item = container::getitem(rt, value, key)?;
        if !is_int(rt, item) {
            return Err(rt.raise(Exc::TypeError, "extra_groups must be integers"));
        }
        if let Ok(gid) = id_converter(rt, item, "gid") {
            result.push(gid as libc::gid_t);
        } else {
            let _ = rt.take_exception();
            return Err(rt.raise(Exc::ValueError, "invalid group id"));
        }
    }
    Ok(result)
}

/// A NUL-terminated pointer array over `strings`.
fn pointers(strings: &[CString]) -> Vec<*const c_char> {
    strings
        .iter()
        .map(|value| value.as_ptr())
        .chain([ptr::null()])
        .collect()
}

/// Runs the `os.register_at_fork` callbacks of `phase` (0 before, 1 child, 2 parent), as
/// `PyOS_BeforeFork`/`PyOS_AfterFork_*` do when `preexec_fn` is given: reverse
/// registration order before the fork, registration order after it; a failing callback is
/// reported as unraisable.
fn run_at_fork(rt: &mut Rt, phase: usize) -> PyResult<()> {
    // SAFETY: native functions run on their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(lists) = Gc::<tuple::Tuple>::downcast(vm.state(&crate::stdlib::posix::ATFORK_STATE))
    else {
        return Ok(());
    };
    let snapshot = typeops::sequence_tuple(&mut vm.rt, tuple::item(lists, phase))?;
    rooted(&mut vm.rt, 1, |rt, roots| {
        roots.set(0, snapshot);
        let callbacks = Gc::<tuple::Tuple>::downcast(roots[0])
            .ok_or_else(|| internal(rt, "callback snapshot"))?;
        let count = tuple::len(callbacks);
        for offset in 0..count {
            let index = if phase == 0 {
                count - 1 - offset
            } else {
                offset
            };
            let callback = tuple::item(callbacks, index);
            if call::call(rt, callback, &[], Value::NONE).is_err() {
                // SAFETY: as above.
                let vm = unsafe { VmThread::from_rt(rt) };
                vm::traceback::write_unraisable(vm, callback);
            }
        }
        Ok(())
    })
}

static FORK_EXEC_SIGNATURE: clinic::Signature = clinic::Signature {
    name: "fork_exec",
    qualified: "_posixsubprocess.fork_exec",
    params: &[
        "args",
        "executable_list",
        "close_fds",
        "pass_fds",
        "cwd",
        "env",
        "p2cread",
        "p2cwrite",
        "c2pread",
        "c2pwrite",
        "errread",
        "errwrite",
        "errpipe_read",
        "errpipe_write",
        "restore_signals",
        "call_setsid",
        "pgid_to_set",
        "gid",
        "extra_groups",
        "uid",
        "child_umask",
        "preexec_fn",
    ],
    positional_only: ARGUMENTS,
    positional: ARGUMENTS,
    required: ARGUMENTS,
};

fn fork_exec(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    launch(rt, args, names, false)
}

/// Node needs only the errno of a failed launch, not a waitable child or the distinction
/// between `noexec:chdir` and an exec failure in CPython's error-pipe protocol.
fn node_spawn(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    launch(rt, args, names, true)
}

fn launch(rt: &mut Rt, args: &[Value], names: Value, node: bool) -> PyResult<Value> {
    let args: [Value; ARGUMENTS] = clinic::bind(rt, &FORK_EXEC_SIGNATURE, args, names)?;
    let close_fds = clinic::flag(rt, args[2], false)?;
    if !rt.has_type_flags(args[3], TypeFlags::TUPLE_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "fork_exec() argument 4 must be tuple, not {}",
                argument_type(rt, args[3])
            ),
        ));
    }
    let mut pipes = [0; 8];
    for (slot, &value) in pipes.iter_mut().zip(&args[6..14]) {
        *slot = clinic::c_int(rt, value, 0)?;
    }
    let [
        p2cread,
        p2cwrite,
        c2pread,
        c2pwrite,
        errread,
        errwrite,
        errpipe_read,
        errpipe_write,
    ] = pipes;
    let restore_signals = clinic::flag(rt, args[14], false)?;
    let call_setsid = clinic::flag(rt, args[15], false)?;
    let pgid_to_set = clinic::c_int(rt, args[16], 0)?;
    let child_umask = clinic::c_int(rt, args[20], 0)?;
    let preexec_fn = args[21];

    // SAFETY: native functions run on their VmThread's runtime.
    if !preexec_fn.is_none() && unsafe { VmThread::from_rt(rt) }.is_finalizing() {
        return Err(rt.raise(
            Exc::PythonFinalizationError,
            "preexec_fn not supported at interpreter shutdown",
        ));
    }
    if close_fds && errpipe_write < 3 {
        return Err(rt.raise(Exc::ValueError, "errpipe_write must be >= 3"));
    }
    let keep = fds_to_keep(rt, args[3])?;
    // Node already has strings: encode them here, as for argv, instead of allocating
    // one guest bytes object per PATH candidate and environment entry at every launch.
    let strings = if node { arguments } else { byte_strings };
    let executables = strings(rt, args[1])?;
    let argv = if args[0].is_none() {
        Vec::new()
    } else {
        arguments(rt, args[0])?
    };
    let environment = if args[5].is_none() {
        crate::stdlib::posix::private_env_cstrings(rt)
    } else {
        Some(strings(rt, args[5])?)
    };
    let cwd = if args[4].is_none() {
        crate::stdlib::posix::private_cwd_cstring(rt)
    } else {
        let raw = fs_path(rt, args[4])?;
        Some(crate::stdlib::posix::resolve_path_cstring(rt, raw))
    };
    let groups = if args[18].is_none() {
        None
    } else {
        Some(extra_groups(rt, args[18])?)
    };
    let gid = if args[17].is_none() {
        None
    } else {
        Some(id_converter(rt, args[17], "gid")? as libc::gid_t)
    };
    let uid = if args[19].is_none() {
        None
    } else {
        Some(id_converter(rt, args[19], "uid")? as libc::uid_t)
    };

    let executable_pointers: Vec<*const c_char> =
        executables.iter().map(|value| value.as_ptr()).collect();
    let argv_pointers = pointers(&argv);
    let environment_pointers = environment.as_deref().map(pointers);
    // SAFETY: sysconf only reads a configuration value.
    let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let child = Child {
        executables: &executable_pointers,
        argv: argv_pointers.as_ptr(),
        envp: environment_pointers
            .as_ref()
            .map_or(ptr::null(), |pointers| pointers.as_ptr()),
        cwd: cwd.as_ref().map_or(ptr::null(), |cwd| cwd.as_ptr()),
        keep: &keep,
        p2cread,
        p2cwrite,
        c2pread,
        c2pwrite,
        errread,
        errwrite,
        errpipe_read,
        errpipe_write,
        close_fds,
        restore_signals,
        call_setsid,
        pgid_to_set,
        groups: groups.as_deref(),
        gid,
        uid,
        umask: child_umask,
        max_fd: if open_max < 0 {
            256
        } else {
            open_max.min(libc::c_long::from(c_int::MAX)) as c_int
        },
    };

    let preexec = !preexec_fn.is_none();
    #[cfg(target_os = "macos")]
    if !preexec && let Some(pid) = child.try_spawn(rt, node)? {
        return int::from_i64(rt, i64::from(pid));
    }
    if preexec {
        run_at_fork(rt, 0)?;
    }
    // SAFETY: the interpreter holds no native lock across this call; without `preexec_fn`
    // the child only runs async-signal-safe code on the data prepared above.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        if preexec {
            crate::stdlib::posix::after_fork_child(rt);
            let _ = run_at_fork(rt, 1);
            // SAFETY: we are the forked child; `preexec_fn` is rooted by the caller's frame.
            unsafe { child.run(Some((&mut *rt, preexec_fn))) }
        }
        // SAFETY: we are the forked child.
        unsafe { child.run(None) }
    }
    let saved_errno = errno();
    if preexec {
        run_at_fork(rt, 2)?;
    }
    if pid == -1 {
        return Err(crate::stdlib::posix::fd::raise_errno(
            rt,
            saved_errno,
            Value::NONE,
        ));
    }
    int::from_i64(rt, i64::from(pid))
}

/// Everything the child needs, prepared in the parent; read without allocating.
struct Child<'a> {
    executables: &'a [*const c_char],
    argv: *const *const c_char,
    envp: *const *const c_char,
    cwd: *const c_char,
    keep: &'a [c_int],
    p2cread: c_int,
    p2cwrite: c_int,
    c2pread: c_int,
    c2pwrite: c_int,
    errread: c_int,
    errwrite: c_int,
    errpipe_read: c_int,
    errpipe_write: c_int,
    close_fds: bool,
    restore_signals: bool,
    call_setsid: bool,
    pgid_to_set: c_int,
    groups: Option<&'a [libc::gid_t]>,
    gid: Option<libc::gid_t>,
    uid: Option<libc::uid_t>,
    umask: c_int,
    max_fd: c_int,
}

/// Why the child did not exec, as reported through the error pipe.
enum Failure {
    /// A system call failed: `errno` and the detail after the second colon (`noexec`
    /// before `preexec_fn` was reached, `noexec:chdir` for the working directory, empty for
    /// `exec` itself).
    Os(c_int, &'static [u8]),
    /// `preexec_fn` raised.
    Preexec,
}

/// `POSIX_CALL`: `-1` becomes a pre-exec failure with the current `errno`.
fn posix(result: c_int) -> Result<c_int, Failure> {
    if result == -1 {
        Err(Failure::Os(errno(), b"noexec"))
    } else {
        Ok(result)
    }
}

/// `_Py_set_inheritable_async_safe`.
fn set_inheritable(fd: c_int, inheritable: bool) -> Result<(), Failure> {
    // SAFETY: F_GETFD takes no third argument.
    let flags = posix(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
    let wanted = if inheritable {
        flags & !libc::FD_CLOEXEC
    } else {
        flags | libc::FD_CLOEXEC
    };
    if wanted != flags {
        // SAFETY: F_SETFD takes an int flags argument.
        posix(unsafe { libc::fcntl(fd, libc::F_SETFD, wanted) })?;
    }
    Ok(())
}

/// Writes all of `data` to `fd`, retrying interrupted writes, ignoring failures (the child
/// cannot report them anyway).
fn write_all(fd: c_int, mut data: &[u8]) {
    while !data.is_empty() {
        // SAFETY: `data` is readable for its length.
        let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if written < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return;
        }
        data = data.get(written as usize..).unwrap_or_default();
    }
}

impl Child<'_> {
    /// Darwin's fork eagerly copies MAP_JIT pages. Express ordinary launches as file
    /// actions instead. CPython needs fork's waitable pid and precise error-pipe report
    /// on failure; the private Node caller can consume a negative spawn errno directly.
    #[cfg(target_os = "macos")]
    fn try_spawn(&self, rt: &mut Rt, direct_errno: bool) -> PyResult<Option<libc::pid_t>> {
        if self.uid.is_some()
            || self.gid.is_some()
            || self.groups.is_some()
            || self.umask >= 0
            || self.errpipe_read < 0
            || (self.call_setsid && self.pgid_to_set >= 0)
            || self.c2pwrite == 0
            || matches!(self.errwrite, 0 | 1)
        {
            // The fork path also handles stdio sources that an earlier dup would overwrite.
            return Ok(None);
        }
        unsafe extern "C" {
            fn posix_spawn_file_actions_addinherit_np(
                actions: *mut libc::posix_spawn_file_actions_t,
                fd: c_int,
            ) -> c_int;
        }
        let mut state = super::posix::spawn::SpawnState::new(rt)?;
        // SAFETY: state owns both initialized objects. All paths and pointer arrays are
        // NUL-terminated and owned by fork_exec until spawn returns. The GIL protects environ.
        unsafe {
            let actions = &raw mut state.actions;
            let attr = &raw mut state.attributes;
            let mut flags = 0;
            if self.close_fds {
                flags |= libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16;
            }
            for &fd in self.keep {
                // Unlike other pass_fds, the error writer retains its original CLOEXEC bit.
                let inherit = fd != self.errpipe_write
                    || libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC == 0;
                if inherit && posix_spawn_file_actions_addinherit_np(actions, fd) != 0 {
                    return Ok(None);
                }
            }
            let closed = [self.p2cwrite, self.c2pread, self.errread, self.errpipe_read];
            for fd in closed {
                if fd != -1 && libc::posix_spawn_file_actions_addclose(actions, fd) != 0 {
                    return Ok(None);
                }
            }
            for (fd, target) in [(self.p2cread, 0), (self.c2pwrite, 1), (self.errwrite, 2)] {
                let error = if fd == target {
                    posix_spawn_file_actions_addinherit_np(actions, target)
                } else if fd != -1 {
                    libc::posix_spawn_file_actions_adddup2(actions, fd, target)
                } else if self.close_fds && !closed.contains(&target) {
                    // Unredirected stdio survives exec only if open and not CLOEXEC.
                    let status = libc::fcntl(target, libc::F_GETFD);
                    if status >= 0 && status & libc::FD_CLOEXEC == 0 {
                        posix_spawn_file_actions_addinherit_np(actions, target)
                    } else {
                        0
                    }
                } else {
                    0
                };
                if error != 0 {
                    return Ok(None);
                }
            }
            if !self.cwd.is_null() {
                // Relative executables must resolve after `chdir(self.cwd)`; fall back to
                // `fork` + `chdir` + `exec` when any candidate is relative.
                if self.executables.iter().any(|&name| *name != b'/' as c_char) {
                    return Ok(None);
                }
                if libc::posix_spawn_file_actions_addchdir_np(actions, self.cwd) != 0 {
                    return Ok(None);
                }
            }
            if self.call_setsid {
                flags |= 0x0400; // POSIX_SPAWN_SETSID (macOS 10.15+).
            }
            if self.pgid_to_set >= 0 {
                flags |= libc::POSIX_SPAWN_SETPGROUP as i16;
                if libc::posix_spawnattr_setpgroup(attr, self.pgid_to_set) != 0 {
                    return Ok(None);
                }
            }
            // Keep the caller's mask; only restore dispositions Python changed at startup.
            if self.restore_signals {
                let mut defaults = 0;
                libc::sigemptyset(&raw mut defaults);
                libc::sigaddset(&raw mut defaults, libc::SIGPIPE);
                libc::sigaddset(&raw mut defaults, libc::SIGXFSZ);
                flags |= libc::POSIX_SPAWN_SETSIGDEF as i16;
                if libc::posix_spawnattr_setsigdefault(attr, &raw const defaults) != 0 {
                    return Ok(None);
                }
            }
            if libc::posix_spawnattr_setflags(attr, flags) != 0 {
                return Ok(None);
            }
            let env = if self.envp.is_null() {
                (*libc::_NSGetEnviron()).cast_const()
            } else {
                self.envp.cast()
            };
            let mut saved = 0;
            let mut error = libc::ENOENT;
            for &name in self.executables {
                let mut pid = 0;
                error = libc::posix_spawn(&raw mut pid, name, actions, attr, self.argv.cast(), env);
                if error == 0 {
                    return Ok(Some(pid));
                }
                // Match exec's PATH search: retain the first non-lookup error.
                if saved == 0 && error != libc::ENOENT && error != libc::ENOTDIR {
                    saved = error;
                }
            }
            if direct_errno {
                let error = if saved != 0 { saved } else { error };
                return Ok(Some(-error));
            }
        }
        Ok(None)
    }

    /// The child side of `fork_exec` (CPython's `child_exec`): never returns.
    ///
    /// # Safety
    /// Called once, in the freshly forked child. With `preexec` it runs Python in that child.
    unsafe fn run(&self, preexec: Option<(&mut Rt, Value)>) -> ! {
        let failure = self.prepare_and_exec(preexec);
        match failure {
            Failure::Os(errno, detail) if errno != 0 => {
                let mut hex = [0_u8; 2 * size_of::<c_int>()];
                let mut start = hex.len();
                let mut value = errno.unsigned_abs();
                while value != 0 && start > 0 {
                    start -= 1;
                    hex[start] = b"0123456789abcdef"[(value % 16) as usize];
                    value /= 16;
                }
                write_all(self.errpipe_write, b"OSError:");
                write_all(self.errpipe_write, hex.get(start..).unwrap_or_default());
                write_all(self.errpipe_write, b":");
                write_all(self.errpipe_write, detail);
            }
            Failure::Os(..) => write_all(self.errpipe_write, b"SubprocessError:0:"),
            Failure::Preexec => {
                write_all(self.errpipe_write, b"SubprocessError:0:");
                write_all(self.errpipe_write, b"Exception occurred in preexec_fn.");
            }
        }
        // SAFETY: `_exit` skips atexit handlers and stdio flushing, as the child must.
        unsafe { libc::_exit(255) }
    }

    /// Every step before and including `exec`; returns only on failure.
    fn prepare_and_exec(&self, preexec: Option<(&mut Rt, Value)>) -> Failure {
        match self.prepare(preexec) {
            Ok(()) => self.exec(),
            Err(failure) => failure,
        }
    }

    fn prepare(&self, preexec: Option<(&mut Rt, Value)>) -> Result<(), Failure> {
        for &fd in self.keep {
            if fd != self.errpipe_write {
                set_inheritable(fd, true)?;
            }
        }
        for fd in [self.p2cwrite, self.c2pread, self.errread] {
            if fd != -1 {
                // SAFETY: closing a descriptor number.
                posix(unsafe { libc::close(fd) })?;
            }
        }
        // SAFETY: as above.
        posix(unsafe { libc::close(self.errpipe_read) })?;

        // When duping, a pipe end that is 0, 1 or 2 could be overwritten (bpo-12607).
        let mut c2pwrite = self.c2pwrite;
        if c2pwrite == 0 {
            // SAFETY: dup of a descriptor number.
            c2pwrite = posix(unsafe { libc::dup(c2pwrite) })?;
            set_inheritable(c2pwrite, false)?;
        }
        let mut errwrite = self.errwrite;
        while errwrite == 0 || errwrite == 1 {
            // SAFETY: as above.
            errwrite = posix(unsafe { libc::dup(errwrite) })?;
            set_inheritable(errwrite, false)?;
        }
        // dup2 clears close-on-exec, but is a no-op when the descriptors are equal.
        for (fd, target) in [(self.p2cread, 0), (c2pwrite, 1), (errwrite, 2)] {
            if fd == target {
                set_inheritable(fd, true)?;
            } else if fd != -1 {
                // SAFETY: dup2 of descriptor numbers.
                posix(unsafe { libc::dup2(fd, target) })?;
            }
        }

        // SAFETY: `cwd` is null or a NUL-terminated path prepared by the parent.
        if !self.cwd.is_null() && unsafe { libc::chdir(self.cwd) } == -1 {
            return Err(Failure::Os(errno(), b"noexec:chdir"));
        }
        if self.umask >= 0 {
            // SAFETY: umask always succeeds.
            unsafe { libc::umask(self.umask as libc::mode_t) };
        }
        if self.restore_signals {
            // `_Py_RestoreSignals`: dispositions Python's start-up changed.
            for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                // SAFETY: resetting a disposition to the default is async-signal-safe.
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
        }
        if self.call_setsid {
            // SAFETY: setsid takes no arguments.
            posix(unsafe { libc::setsid() })?;
        }
        if self.pgid_to_set >= 0 {
            // SAFETY: setpgid takes scalars.
            posix(unsafe { libc::setpgid(0, self.pgid_to_set) })?;
        }
        if let Some(groups) = self.groups {
            // SAFETY: `groups` holds `len` gids; the length is bounded by NGROUPS_MAX.
            posix(unsafe { libc::setgroups(groups.len() as _, groups.as_ptr()) })?;
        }
        if let Some(gid) = self.gid {
            // SAFETY: setregid takes scalars.
            posix(unsafe { libc::setregid(gid, gid) })?;
        }
        if let Some(uid) = self.uid {
            // SAFETY: setreuid takes scalars.
            posix(unsafe { libc::setreuid(uid, uid) })?;
        }

        // From here on, failures are reported without "noexec".
        if let Some((rt, function)) = preexec
            && call::call(rt, function, &[], Value::NONE).is_err()
        {
            return Err(Failure::Preexec);
        }
        if self.close_fds {
            self.close_open_fds();
        }
        Ok(())
    }

    /// Tries each executable in turn (`os._execvpe`'s search order); reports the first error
    /// other than `ENOENT`/`ENOTDIR`, else the last one.
    fn exec(&self) -> Failure {
        let mut saved = 0;
        for &executable in self.executables {
            // SAFETY: NUL-terminated path; `argv`/`envp` are NULL-terminated arrays prepared
            // by the parent (an absent environment inherits the parent's with `execv`).
            unsafe {
                if self.envp.is_null() {
                    libc::execv(executable, self.argv);
                } else {
                    libc::execve(executable, self.argv, self.envp);
                }
            }
            let error = errno();
            if error != libc::ENOENT && error != libc::ENOTDIR && saved == 0 {
                saved = error;
            }
        }
        Failure::Os(if saved != 0 { saved } else { errno() }, b"")
    }

    fn kept(&self, fd: c_int) -> bool {
        self.keep.binary_search(&fd).is_ok()
    }

    /// Closes every descriptor from 3 up that is not kept, ignoring errors.
    fn close_from(&self, start: c_int, end: c_int) {
        for fd in start..end {
            if !self.kept(fd) {
                // SAFETY: closing a descriptor number.
                unsafe { libc::close(fd) };
            }
        }
    }

    /// `_close_open_fds`: Linux closes the ranges between kept descriptors with
    /// `close_range`, falling back to every number below `_SC_OPEN_MAX`.
    #[cfg(target_os = "linux")]
    fn close_open_fds(&self) {
        let mut start: c_int = 3;
        let mut failed = false;
        for &fd in self.keep.iter().chain([&c_int::MAX]) {
            if fd < start {
                continue;
            }
            if fd > start && !failed {
                // SAFETY: close_range takes scalars; it closes [start, fd - 1].
                let result = unsafe {
                    libc::syscall(libc::SYS_close_range, start as u32, (fd - 1) as u32, 0)
                };
                failed = result != 0;
            }
            start = fd.saturating_add(1);
        }
        if failed {
            self.close_from(3, self.max_fd);
        }
    }

    /// `_close_open_fds`: macOS lists the open descriptors with `proc_pidinfo` into a stack
    /// buffer, falling back to every number below `_SC_OPEN_MAX` when the list does not fit.
    #[cfg(target_os = "macos")]
    fn close_open_fds(&self) {
        const CAPACITY: usize = 2048;
        let mut list = [core::mem::MaybeUninit::<libc::proc_fdinfo>::uninit(); CAPACITY];
        let size = size_of_val(&list) as c_int;
        // SAFETY: the buffer is writable for `size` bytes; the call is a system call wrapper.
        let filled = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                list.as_mut_ptr().cast(),
                size,
            )
        };
        let count = usize::try_from(filled).unwrap_or(0) / size_of::<libc::proc_fdinfo>();
        if filled <= 0 || count >= CAPACITY {
            self.close_from(3, self.max_fd);
            return;
        }
        for entry in list.iter().take(count) {
            // SAFETY: the kernel initialised the first `count` entries.
            let fd = unsafe { entry.assume_init_ref() }.proc_fd;
            if fd >= 3 && !self.kept(fd) {
                // SAFETY: closing a descriptor number from the snapshot.
                unsafe { libc::close(fd) };
            }
        }
    }

    /// `_close_open_fds`: every number below `_SC_OPEN_MAX`.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn close_open_fds(&self) {
        self.close_from(3, self.max_fd);
    }
}
