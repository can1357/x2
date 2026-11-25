//! Process groups, sessions, credentials, priorities, the `wait` family, `system` and
//! process-wide facts (`getloadavg`, `getlogin`, `ctermid`).

use super::*;
use crate::stdlib::clinic::{self, Signature};
use crate::stdlib::posixsubprocess::{id_converter, id_value};
use crate::stdlib::release;

/// Installs the process services.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

/// A positional-only signature of `posix`.
const fn positional(
    name: &'static str,
    qualified: &'static str,
    params: &'static [&'static str],
) -> Signature {
    Signature {
        name,
        qualified,
        params,
        positional_only: params.len(),
        positional: params.len(),
        required: params.len(),
    }
}

/// `NGROUPS_MAX`, CPython's bound on `setgroups` and the `getgrouplist` buffer.
#[cfg(target_os = "macos")]
const MAX_GROUPS: usize = 16;
/// `NGROUPS_MAX`, CPython's bound on `setgroups` and the `getgrouplist` buffer.
#[cfg(not(target_os = "macos"))]
const MAX_GROUPS: usize = 65536;

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Clears `errno` before a call whose `-1` result is also a valid value.
fn reset_errno() {
    super::descriptors::clear_errno();
}

/// A `pid_t` argument.
fn pid_arg(rt: &mut Rt, value: Value) -> PyResult<libc::pid_t> {
    fd(rt, value)
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

fn getpgid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid] = bind(rt, "getpgid", args, names, ["pid"], 1, 1)?;
    let pid = pid_arg(rt, pid)?;
    // SAFETY: scalar argument.
    let group = unsafe { libc::getpgid(pid) };
    if group < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(group))
}

fn getsid(rt: &mut Rt, _: Value, pid: Value) -> PyResult<Value> {
    let pid = pid_arg(rt, pid)?;
    // SAFETY: scalar argument.
    let session = unsafe { libc::getsid(pid) };
    if session < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(session))
}

fn getpriority(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [which, who] = bind(rt, "getpriority", args, names, ["which", "who"], 2, 2)?;
    let which = fd(rt, which)?;
    let who = fd(rt, who)?;
    reset_errno();
    // SAFETY: scalar arguments; `-1` is ambiguous, hence the errno check.
    let priority = unsafe { libc::getpriority(which as _, who as _) };
    if priority == -1 && errno() != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(priority))
}

fn setpriority(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [which, who, priority] = bind(
        rt,
        "setpriority",
        args,
        names,
        ["which", "who", "priority"],
        3,
        3,
    )?;
    let which = fd(rt, which)?;
    let who = fd(rt, who)?;
    let priority = fd(rt, priority)?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setpriority(which as _, who as _, priority) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn getgroups(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: a zero-sized request only counts the groups.
    let count = unsafe { libc::getgroups(0, core::ptr::null_mut()) };
    if count < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    let mut groups = vec![0 as libc::gid_t; count as usize];
    // SAFETY: `groups` holds `count` writable gids.
    let count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    if count < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    groups.truncate(count as usize);
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    for gid in groups {
        let value = id_value(rt, gid)?;
        list::append(rt, items, value)?;
    }
    Ok(result)
}

static SETGROUPS: Signature = positional("setgroups", "posix.setgroups", &["groups"]);

fn setgroups(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [groups] = clinic::bind(rt, &SETGROUPS, args, names)?;
    let ty = rt.type_of(groups);
    if ty.slot(objects::Slot::GetItem).is_none()
        || rt.has_type_flags(groups, objects::TypeFlags::DICT_SUBCLASS)
    {
        return Err(rt.raise(Exc::TypeError, "setgroups argument must be a sequence"));
    }
    let count = objects::container::len(rt, groups)?;
    if count > MAX_GROUPS {
        return Err(rt.raise(Exc::ValueError, "too many groups"));
    }
    let mut list = Vec::with_capacity(count);
    for index in 0..count {
        let key = small(index as i64);
        let item = objects::container::getitem(rt, groups, key)?;
        if !item.is_int_or_bool() && !rt.has_type_flags(item, objects::TypeFlags::INT_SUBCLASS) {
            return Err(rt.raise(Exc::TypeError, "groups must be integers"));
        }
        list.push(id_converter(rt, item, "gid")? as libc::gid_t);
    }
    // SAFETY: `list` holds `count` gids, bounded by NGROUPS_MAX.
    let result = unsafe { libc::setgroups(list.len() as _, list.as_ptr()) };
    status(rt, result, Value::NONE, Value::NONE)
}

static GETGROUPLIST: Signature =
    positional("getgrouplist", "posix.getgrouplist", &["user", "group"]);

fn getgrouplist(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [user, group] = clinic::bind(rt, &GETGROUPLIST, args, names)?;
    if !rt.has_type_flags(user, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "getgrouplist() argument 1 must be str, not {}",
                crate::stdlib::clinic::argument_type(rt, user)
            ),
        ));
    }
    let user = path(rt, user, "getgrouplist", PathKind::Plain)?;
    // macOS takes an `int` base group, glibc a `gid_t`.
    #[cfg(target_os = "macos")]
    let base = clinic::c_int(rt, group, 0)?;
    #[cfg(not(target_os = "macos"))]
    let base = id_converter(rt, group, "gid")? as libc::gid_t;
    let mut capacity = MAX_GROUPS.max(17);
    let groups = loop {
        let mut groups = vec![0 as _; capacity];
        let mut count = capacity as libc::c_int;
        // SAFETY: `groups` holds `count` writable entries; the user name is terminated.
        let result = unsafe {
            libc::getgrouplist(user.c.as_ptr(), base, groups.as_mut_ptr(), &raw mut count)
        };
        if result != -1 {
            groups.truncate(count.max(0) as usize);
            break groups;
        }
        if capacity >= (libc::c_int::MAX / 2) as usize {
            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
        }
        capacity = (count.max(0) as usize).max(capacity * 2);
    };
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    for group in groups {
        // macOS reports its `int` entries as C `unsigned long`s (so -1 is 2**64 - 1).
        #[cfg(target_os = "macos")]
        let value = int::from_i128(rt, i128::from(group as libc::c_ulong))?;
        #[cfg(not(target_os = "macos"))]
        let value = id_value(rt, group)?;
        list::append(rt, items, value)?;
    }
    Ok(result)
}

static INITGROUPS: Signature = positional("initgroups", "posix.initgroups", &["username", "gid"]);

fn initgroups(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [user, group] = clinic::bind(rt, &INITGROUPS, args, names)?;
    let user = crate::stdlib::posix::fd::fs_path(rt, user)?;
    #[cfg(target_os = "macos")]
    let base = clinic::c_int(rt, group, 0)?;
    #[cfg(not(target_os = "macos"))]
    let base = id_converter(rt, group, "gid")? as libc::gid_t;
    // SAFETY: the user name is terminated.
    let result = unsafe { libc::initgroups(user.as_ptr(), base as _) };
    status(rt, result, Value::NONE, Value::NONE)
}

static KILLPG: Signature = positional("killpg", "posix.killpg", &["pgid", "signal"]);

fn killpg(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pgid, signal] = clinic::bind(rt, &KILLPG, args, names)?;
    let pgid = pid_arg(rt, pgid)?;
    let signal = fd(rt, signal)?;
    audit(
        rt,
        "os.killpg",
        &[small(i64::from(pgid)), small(i64::from(signal))],
    )?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::killpg(pgid, signal) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn nice(rt: &mut Rt, _: Value, increment: Value) -> PyResult<Value> {
    let increment = fd(rt, increment)?;
    reset_errno();
    // SAFETY: scalar argument; `-1` is ambiguous, hence the errno check.
    let value = unsafe { libc::nice(increment) };
    if value == -1 && errno() != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(value))
}

static SETPGID: Signature = positional("setpgid", "posix.setpgid", &["pid", "pgrp"]);

fn setpgid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, group] = clinic::bind(rt, &SETPGID, args, names)?;
    let pid = pid_arg(rt, pid)?;
    let group = pid_arg(rt, group)?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setpgid(pid, group) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn setpgrp(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: `setpgid(0, 0)` is POSIX's `setpgrp()`.
    let result = unsafe { libc::setpgid(0, 0) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn setsid(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: no arguments.
    let result = unsafe { libc::setsid() };
    status(
        rt,
        if result < 0 { -1 } else { 0 },
        Value::NONE,
        Value::NONE,
    )
}

macro_rules! set_id {
    ($name:ident, $call:ident, $kind:literal, $ty:ty) => {
        fn $name(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
            let id = id_converter(rt, value, $kind)? as $ty;
            // SAFETY: scalar argument.
            let result = unsafe { libc::$call(id) };
            status(rt, result, Value::NONE, Value::NONE)
        }
    };
}
set_id!(setuid, setuid, "uid", libc::uid_t);
set_id!(seteuid, seteuid, "uid", libc::uid_t);
set_id!(setgid, setgid, "gid", libc::gid_t);
set_id!(setegid, setegid, "gid", libc::gid_t);

static SETREUID: Signature = positional("setreuid", "posix.setreuid", &["ruid", "euid"]);
static SETREGID: Signature = positional("setregid", "posix.setregid", &["rgid", "egid"]);

fn setreuid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [real, effective] = clinic::bind(rt, &SETREUID, args, names)?;
    let real = id_converter(rt, real, "uid")? as libc::uid_t;
    let effective = id_converter(rt, effective, "uid")? as libc::uid_t;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setreuid(real, effective) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn setregid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [real, effective] = clinic::bind(rt, &SETREGID, args, names)?;
    let real = id_converter(rt, real, "gid")? as libc::gid_t;
    let effective = id_converter(rt, effective, "gid")? as libc::gid_t;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setregid(real, effective) };
    status(rt, result, Value::NONE, Value::NONE)
}

/// `getresuid()`/`getresgid()` (Linux).
#[cfg(target_os = "linux")]
fn getresuid(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut ids = [0 as libc::uid_t; 3];
    let [real, effective, saved] = &mut ids;
    // SAFETY: three writable ids.
    let result = unsafe { libc::getresuid(real, effective, saved) };
    resolved_ids(rt, result, ids)
}

#[cfg(target_os = "linux")]
fn getresgid(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut ids = [0 as libc::gid_t; 3];
    let [real, effective, saved] = &mut ids;
    // SAFETY: three writable ids.
    let result = unsafe { libc::getresgid(real, effective, saved) };
    resolved_ids(rt, result, ids)
}

#[cfg(target_os = "linux")]
fn resolved_ids(rt: &mut Rt, result: libc::c_int, ids: [u32; 3]) -> PyResult<Value> {
    if result < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    let mut values = [Value::NONE; 3];
    for (slot, id) in values.iter_mut().zip(ids) {
        *slot = id_value(rt, id)?;
    }
    tuple::from_slice(rt, &values)
}

#[cfg(target_os = "linux")]
static SETRESUID: Signature = positional("setresuid", "posix.setresuid", &["ruid", "euid", "suid"]);
#[cfg(target_os = "linux")]
static SETRESGID: Signature = positional("setresgid", "posix.setresgid", &["rgid", "egid", "sgid"]);

#[cfg(target_os = "linux")]
fn setresuid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ids: [Value; 3] = clinic::bind(rt, &SETRESUID, args, names)?;
    let mut converted = [0; 3];
    for (slot, id) in converted.iter_mut().zip(ids) {
        *slot = id_converter(rt, id, "uid")?;
    }
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setresuid(converted[0], converted[1], converted[2]) };
    status(rt, result, Value::NONE, Value::NONE)
}

#[cfg(target_os = "linux")]
fn setresgid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ids: [Value; 3] = clinic::bind(rt, &SETRESGID, args, names)?;
    let mut converted = [0; 3];
    for (slot, id) in converted.iter_mut().zip(ids) {
        *slot = id_converter(rt, id, "gid")?;
    }
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setresgid(converted[0], converted[1], converted[2]) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn sched_priority(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    function: &str,
    call: unsafe extern "C" fn(libc::c_int) -> libc::c_int,
) -> PyResult<Value> {
    let [policy] = bind(rt, function, args, names, ["policy"], 1, 1)?;
    let policy = fd(rt, policy)?;
    // SAFETY: scalar argument.
    let result = unsafe { call(policy) };
    if result < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(result))
}

fn sched_get_priority_max(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    sched_priority(
        rt,
        args,
        names,
        "sched_get_priority_max",
        libc::sched_get_priority_max,
    )
}

fn sched_get_priority_min(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    sched_priority(
        rt,
        args,
        names,
        "sched_get_priority_min",
        libc::sched_get_priority_min,
    )
}

fn sched_yield(_: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: no arguments; it cannot fail.
    unsafe { libc::sched_yield() };
    Ok(Value::NONE)
}

/// Runs a wait with the GIL released, retrying an interrupted wait after running signal
/// handlers (PEP 475); `call` returns the child's pid (`-1` on failure) and its outputs.
fn retry_wait<T: Send>(
    rt: &mut Rt,
    mut call: impl FnMut() -> (libc::pid_t, T) + Send,
) -> PyResult<(libc::pid_t, T)> {
    let waited = release::syscall(rt, || {
        let (pid, outputs) = call();
        if pid < 0 {
            Err(release::errno())
        } else {
            Ok((pid, outputs))
        }
    })?;
    waited.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))
}

fn wait(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let (pid, status_word) = if let Some(signal) = release::interrupt_signal(rt) {
        release::wait_pid_interruptible(rt, -1, 0, &signal)?
            .map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))?
    } else {
        retry_wait(rt, || {
            let mut status_word = 0;
            // SAFETY: `status_word` is writable.
            (unsafe { libc::wait(&raw mut status_word) }, status_word)
        })?
    };
    let pid = int::from_i64(rt, i64::from(pid))?;
    let status_word = int::from_i64(rt, i64::from(status_word))?;
    tuple::from_slice(rt, &[pid, status_word])
}

/// `(pid, status, resource.struct_rusage)`, importing `resource` as CPython does.
fn wait_with_usage(
    rt: &mut Rt,
    pid: libc::pid_t,
    status_word: libc::c_int,
    usage: &libc::rusage,
) -> PyResult<Value> {
    // SAFETY: native calls run on their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "resource")?;
    vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, small(0))?;
    let usage = crate::stdlib::resource::rusage_value(&mut vm.rt, usage)?;
    let mut values = [Value::NONE, Value::NONE, usage];
    values[0] = int::from_i64(&mut vm.rt, i64::from(pid))?;
    values[1] = int::from_i64(&mut vm.rt, i64::from(status_word))?;
    tuple::from_slice(&mut vm.rt, &values)
}

fn wait4_interruptible(
    rt: &mut Rt,
    pid: libc::pid_t,
    options: libc::c_int,
) -> PyResult<(libc::pid_t, (libc::c_int, libc::rusage))> {
    if options & libc::WNOHANG == 0 && release::interrupt_signal(rt).is_some() {
        let waited = release::retry_wait_interruptible(rt, || {
            let mut status_word = 0;
            // SAFETY: an all-zero rusage is valid output storage.
            let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
            // SAFETY: both outputs are writable; `WNOHANG` never blocks.
            let child = unsafe {
                libc::wait4(pid, &raw mut status_word, options | libc::WNOHANG, &raw mut usage)
            };
            if child < 0 {
                Err(release::errno())
            } else if child == 0 {
                Ok(None)
            } else {
                Ok(Some((child, (status_word, usage))))
            }
        })?;
        return waited.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE));
    }
    retry_wait(rt, || {
        let mut status_word = 0;
        // SAFETY: an all-zero rusage is valid output storage.
        let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
        // SAFETY: both outputs are writable.
        let child = unsafe { libc::wait4(pid, &raw mut status_word, options, &raw mut usage) };
        (child, (status_word, usage))
    })
}

fn wait3(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [options] = bind(rt, "wait3", args, names, ["options"], 1, 1)?;
    let options = fd(rt, options)?;
    let (pid, (status_word, usage)) = wait4_interruptible(rt, -1, options)?;
    wait_with_usage(rt, pid, status_word, &usage)
}

fn wait4(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, options] = bind(rt, "wait4", args, names, ["pid", "options"], 2, 2)?;
    let pid = pid_arg(rt, pid)?;
    let options = fd(rt, options)?;
    let (child, (status_word, usage)) = wait4_interruptible(rt, pid, options)?;
    wait_with_usage(rt, child, status_word, &usage)
}

static WAITID: Signature = positional("waitid", "posix.waitid", &["idtype", "id", "options"]);

fn waitid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [idtype, id, options] = clinic::bind(rt, &WAITID, args, names)?;
    let idtype = fd(rt, idtype)?;
    let id = fd(rt, id)?;
    let options = fd(rt, options)?;
    // PEP 475: an interrupted wait runs signal handlers (which may raise) and retries.
    let waited = if options & libc::WNOHANG == 0 && release::interrupt_signal(rt).is_some() {
        release::retry_wait_interruptible(rt, || {
            // SAFETY: an all-zero siginfo is valid output storage.
            let mut info: libc::siginfo_t = unsafe { core::mem::zeroed() };
            // SAFETY: `info` is writable; `WNOHANG` never blocks.
            let result = unsafe {
                libc::waitid(
                    idtype as libc::idtype_t,
                    id as libc::id_t,
                    &raw mut info,
                    options | libc::WNOHANG,
                )
            };
            if result < 0 {
                return Err(release::errno());
            }
            // SAFETY: waitid filled the siginfo (with `si_pid == 0` when no child is ready).
            let (pid, uid, status_word) =
                unsafe { (info.si_pid(), info.si_uid(), info.si_status()) };
            if pid == 0 {
                Ok(None)
            } else {
                Ok(Some((pid, uid, info.si_signo, status_word, info.si_code)))
            }
        })?
    } else {
        release::syscall(rt, || {
            // SAFETY: an all-zero siginfo is valid output storage.
            let mut info: libc::siginfo_t = unsafe { core::mem::zeroed() };
            // SAFETY: `info` is writable; the id type is validated by the kernel.
            let result = unsafe {
                libc::waitid(
                    idtype as libc::idtype_t,
                    id as libc::id_t,
                    &raw mut info,
                    options,
                )
            };
            if result < 0 {
                return Err(release::errno());
            }
            // SAFETY: waitid filled the siginfo for the reported child.
            let (pid, uid, status_word) =
                unsafe { (info.si_pid(), info.si_uid(), info.si_status()) };
            Ok((pid, uid, info.si_signo, status_word, info.si_code))
        })?
    };
    let (pid, uid, signo, status_word, code) =
        waited.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))?;
    if pid == 0 {
        return Ok(Value::NONE);
    }
    let values = [
        int::from_i64(rt, i64::from(pid))?,
        id_value(rt, uid)?,
        small(i64::from(signo)),
        small(i64::from(status_word)),
        small(i64::from(code)),
    ];
    super::records::record(rt, &super::records::WAITID_RESULT, &values)
}

/// Runs `/bin/sh -c <command>` with `posix_spawn`, in the private cwd and environment of the
/// interpreter (ADR 0207), returning the raw wait status (or `-1` if spawning fails), matching
/// `libc::system`.
///
/// On a thread `_x2.interrupt` can target the shell leads its own process group and the wait
/// is interruptible: an interrupt kills the group, reaps the shell and raises
/// `KeyboardInterrupt` (ADR 0209).
fn system_spawned(
    rt: &mut Rt,
    command: &CStr,
    private_cwd: Option<&CStr>,
    private_env: Option<&[CString]>,
) -> PyResult<i32> {
    let sh = c"/bin/sh";
    let dash_c = c"-c";
    let argv: [*mut libc::c_char; 4] = [
        sh.as_ptr().cast_mut(),
        dash_c.as_ptr().cast_mut(),
        command.as_ptr().cast_mut(),
        core::ptr::null_mut(),
    ];
    let owned_env;
    let env_slice: &[CString] = match private_env {
        Some(vars) => vars,
        None => {
            owned_env = super::spawn::inherited_environment();
            &owned_env
        }
    };
    let mut envp: Vec<*mut libc::c_char> = env_slice
        .iter()
        .map(|entry| entry.as_ptr().cast_mut())
        .collect();
    envp.push(core::ptr::null_mut());
    let signal = release::interrupt_signal(rt);

    let mut state = super::spawn::SpawnState::new(rt)?;
    if let Some(dir) = private_cwd {
        // SAFETY: `state.actions` is initialized and `dir` is NUL-terminated.
        let err = unsafe {
            libc::posix_spawn_file_actions_addchdir_np(&raw mut state.actions, dir.as_ptr())
        };
        if err != 0 {
            return Ok(-1);
        }
    }
    if signal.is_some() {
        // SAFETY: `state.attributes` is initialized; process group 0 is the child's own pid.
        let err = unsafe {
            libc::posix_spawnattr_setpgroup(&raw mut state.attributes, 0);
            libc::posix_spawnattr_setflags(
                &raw mut state.attributes,
                libc::POSIX_SPAWN_SETPGROUP as libc::c_short,
            )
        };
        if err != 0 {
            return Ok(-1);
        }
    }
    // SAFETY: all pointers stay alive until `posix_spawn` returns.
    let inputs = unsafe {
        release::Detached::new((
            &raw const state.actions,
            &raw const state.attributes,
            argv.as_ptr(),
            envp.as_ptr(),
        ))
    };
    let pid = release::released(rt, || {
        let (actions, attributes, argv, envp) = inputs.into_inner();
        let mut pid = 0;
        // SAFETY: valid spawn inputs; `sh` is a static C string.
        let err = unsafe {
            libc::posix_spawn(&raw mut pid, sh.as_ptr(), actions, attributes, argv, envp)
        };
        if err == 0 { pid } else { -1 }
    });
    drop(state);

    if pid < 0 {
        return Ok(-1);
    }
    let waited = if let Some(signal) = signal {
        match release::wait_pid_interruptible(rt, pid, 0, &signal) {
            Ok(waited) => waited,
            Err(raised) => {
                // SAFETY: the shell leads its own process group, which this call started.
                unsafe { libc::killpg(pid, libc::SIGKILL) };
                let mut status = 0;
                // SAFETY: `status` is writable; the killed shell exits at once.
                while unsafe { libc::waitpid(pid, &raw mut status, 0) } < 0
                    && release::errno() == libc::EINTR
                {}
                return Err(raised);
            }
        }
    } else {
        release::syscall(rt, || {
            let mut status = 0;
            // SAFETY: `status` is writable storage.
            let res = unsafe { libc::waitpid(pid, &raw mut status, 0) };
            if res < 0 {
                Err(release::errno())
            } else {
                Ok((res, status))
            }
        })?
    };
    Ok(match waited {
        Ok((_, status)) => status,
        Err(_) => -1,
    })
}

fn system(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [command] = bind(rt, "system", args, names, ["command"], 1, 1)?;
    let encoded = crate::stdlib::posix::fd::fs_path(rt, command)?;
    audit(rt, "os.system", &[command])?;
    let private_cwd = private_cwd_cstring(rt);
    let private_env = private_env_cstrings(rt);
    if private_cwd.is_some() || private_env.is_some() || release::interrupt_signal(rt).is_some()
    {
        let result = system_spawned(
            rt,
            &encoded,
            private_cwd.as_deref(),
            private_env.as_deref(),
        )?;
        return int::from_i64(rt, i64::from(result));
    }
    let command: &CStr = &encoded;
    // CPython releases the GIL around `system` (it waits for the shell).
    let result = release::released(rt, || {
        // SAFETY: the command is NUL-terminated.
        unsafe { libc::system(command.as_ptr()) }
    });
    int::from_i64(rt, i64::from(result))
}

fn abort(_: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: abort never returns.
    unsafe { libc::abort() }
}

fn getloadavg(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut loads = [0.0_f64; 3];
    // SAFETY: three writable doubles.
    if unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) } != 3 {
        return Err(rt.raise(Exc::OSError, "Load averages are unobtainable"));
    }
    tuple::from_slice(rt, &loads.map(Value::from_f64))
}

fn getlogin(rt: &mut Rt, _: Value) -> PyResult<Value> {
    reset_errno();
    // SAFETY: getlogin returns null or a NUL-terminated static name.
    let name = unsafe { libc::getlogin() };
    if name.is_null() {
        let error = errno();
        if error != 0 {
            return Err(os_error(rt, error, Value::NONE, Value::NONE));
        }
        return Err(rt.raise(Exc::OSError, "unable to determine login name"));
    }
    // SAFETY: as above.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes().to_vec();
    decode_path(rt, &name)
}

unsafe extern "C" {
    /// POSIX `ctermid` (not bound by the `libc` crate on macOS).
    fn ctermid(buffer: *mut libc::c_char) -> *mut libc::c_char;
}

fn ctermid_function(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // L_ctermid is 1024 on macOS and 9 on glibc; this buffer holds either.
    let mut buffer = [0 as libc::c_char; 1024];
    // SAFETY: the buffer is at least L_ctermid bytes.
    let name = unsafe { ctermid(buffer.as_mut_ptr()) };
    if name.is_null() {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // SAFETY: ctermid wrote a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes().to_vec();
    decode_path(rt, &name)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("getpgid", NativeFn::Keywords(getpgid)),
    MethodDef::method("getsid", NativeFn::OneArg(getsid)),
    MethodDef::method("getpriority", NativeFn::Keywords(getpriority)),
    MethodDef::method("setpriority", NativeFn::Keywords(setpriority)),
    MethodDef::method("getgroups", NativeFn::NoArgs(getgroups)),
    MethodDef::method("setgroups", NativeFn::Keywords(setgroups)),
    MethodDef::method("getgrouplist", NativeFn::Keywords(getgrouplist)),
    MethodDef::method("initgroups", NativeFn::Keywords(initgroups)),
    MethodDef::method("killpg", NativeFn::Keywords(killpg)),
    MethodDef::method("nice", NativeFn::OneArg(nice)),
    MethodDef::method("setpgid", NativeFn::Keywords(setpgid)),
    MethodDef::method("setpgrp", NativeFn::NoArgs(setpgrp)),
    MethodDef::method("setsid", NativeFn::NoArgs(setsid)),
    MethodDef::method("setuid", NativeFn::OneArg(setuid)),
    MethodDef::method("seteuid", NativeFn::OneArg(seteuid)),
    MethodDef::method("setgid", NativeFn::OneArg(setgid)),
    MethodDef::method("setegid", NativeFn::OneArg(setegid)),
    MethodDef::method("setreuid", NativeFn::Keywords(setreuid)),
    MethodDef::method("setregid", NativeFn::Keywords(setregid)),
    #[cfg(target_os = "linux")]
    MethodDef::method("getresuid", NativeFn::NoArgs(getresuid)),
    #[cfg(target_os = "linux")]
    MethodDef::method("getresgid", NativeFn::NoArgs(getresgid)),
    #[cfg(target_os = "linux")]
    MethodDef::method("setresuid", NativeFn::Keywords(setresuid)),
    #[cfg(target_os = "linux")]
    MethodDef::method("setresgid", NativeFn::Keywords(setresgid)),
    MethodDef::method(
        "sched_get_priority_max",
        NativeFn::Keywords(sched_get_priority_max),
    ),
    MethodDef::method(
        "sched_get_priority_min",
        NativeFn::Keywords(sched_get_priority_min),
    ),
    MethodDef::method("sched_yield", NativeFn::NoArgs(sched_yield)),
    MethodDef::method("wait", NativeFn::NoArgs(wait)),
    MethodDef::method("wait3", NativeFn::Keywords(wait3)),
    MethodDef::method("wait4", NativeFn::Keywords(wait4)),
    MethodDef::method("waitid", NativeFn::Keywords(waitid)),
    MethodDef::method("system", NativeFn::Keywords(system)),
    MethodDef::method("abort", NativeFn::NoArgs(abort)),
    MethodDef::method("getloadavg", NativeFn::NoArgs(getloadavg)),
    MethodDef::method("getlogin", NativeFn::NoArgs(getlogin)),
    MethodDef::method("ctermid", NativeFn::NoArgs(ctermid_function)),
];
