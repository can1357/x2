//! POSIX stat, terminal, process-time and system-name struct sequences.

use super::*;
use crate::stdlib::release;
use core::mem::MaybeUninit;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use vm::TypeKey;

/// Registry identity of `os.stat_result`.
pub static STAT_RESULT: TypeKey = TypeKey::new("os.stat_result");
/// Registry identity of `os.terminal_size`.
pub static TERMINAL_SIZE: TypeKey = TypeKey::new("os.terminal_size");
/// Registry identity of `posix.times_result`.
pub static TIMES_RESULT: TypeKey = TypeKey::new("posix.times_result");
/// Registry identity of `posix.uname_result`.
pub static UNAME_RESULT: TypeKey = TypeKey::new("posix.uname_result");
/// Registry identity of `os.statvfs_result`.
pub static STATVFS_RESULT: TypeKey = TypeKey::new("os.statvfs_result");
/// Registry identity of `posix.waitid_result`.
pub static WAITID_RESULT: TypeKey = TypeKey::new("posix.waitid_result");

static STAT_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("st_mode", Some("protection bits")),
    StructSeqField::named("st_ino", Some("inode")),
    StructSeqField::named("st_dev", Some("device")),
    StructSeqField::named("st_nlink", Some("number of hard links")),
    StructSeqField::named("st_uid", Some("user ID of owner")),
    StructSeqField::named("st_gid", Some("group ID of owner")),
    StructSeqField::named("st_size", Some("total size, in bytes")),
    StructSeqField::unnamed(),
    StructSeqField::unnamed(),
    StructSeqField::unnamed(),
    StructSeqField::named("st_atime", Some("time of last access")).with_default_from(7),
    StructSeqField::named("st_mtime", Some("time of last modification")).with_default_from(8),
    StructSeqField::named("st_ctime", Some("time of last change")).with_default_from(9),
    StructSeqField::named("st_atime_ns", Some("time of last access in nanoseconds")),
    StructSeqField::named(
        "st_mtime_ns",
        Some("time of last modification in nanoseconds"),
    ),
    StructSeqField::named("st_ctime_ns", Some("time of last change in nanoseconds")),
    StructSeqField::named("st_blksize", Some("blocksize for filesystem I/O")),
    StructSeqField::named("st_blocks", Some("number of blocks allocated")),
    StructSeqField::named("st_rdev", Some("device type")),
    #[cfg(target_os = "macos")]
    StructSeqField::named("st_flags", Some("user defined flags for file")),
    #[cfg(target_os = "macos")]
    StructSeqField::named("st_gen", Some("generation number")),
    #[cfg(target_os = "macos")]
    StructSeqField::named("st_birthtime", Some("time of creation")),
];
static TERMINAL_FIELDS: &[StructSeqField] = &[
    StructSeqField::named(
        "columns",
        Some("width of the terminal window in characters"),
    ),
    StructSeqField::named("lines", Some("height of the terminal window in characters")),
];
static TIMES_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("user", Some("user time")),
    StructSeqField::named("system", Some("system time")),
    StructSeqField::named("children_user", Some("user time of children")),
    StructSeqField::named("children_system", Some("system time of children")),
    StructSeqField::named(
        "elapsed",
        Some("elapsed time since an arbitrary point in the past"),
    ),
];
static UNAME_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("sysname", Some("operating system name")),
    StructSeqField::named(
        "nodename",
        Some("name of machine on network (implementation-defined)"),
    ),
    StructSeqField::named("release", Some("operating system release")),
    StructSeqField::named("version", Some("operating system version")),
    StructSeqField::named("machine", Some("hardware identifier")),
];

static STATVFS_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("f_bsize", None),
    StructSeqField::named("f_frsize", None),
    StructSeqField::named("f_blocks", None),
    StructSeqField::named("f_bfree", None),
    StructSeqField::named("f_bavail", None),
    StructSeqField::named("f_files", None),
    StructSeqField::named("f_ffree", None),
    StructSeqField::named("f_favail", None),
    StructSeqField::named("f_flag", None),
    StructSeqField::named("f_namemax", None),
    StructSeqField::named("f_fsid", None),
];
static WAITID_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("si_pid", None),
    StructSeqField::named("si_uid", None),
    StructSeqField::named("si_signo", None),
    StructSeqField::named("si_status", None),
    StructSeqField::named("si_code", None),
];

/// Registers the record types and their producing native functions.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (key, name, namespace, fields, count, doc) in [
        (
            &STATVFS_RESULT,
            "statvfs_result",
            "os",
            STATVFS_FIELDS,
            10,
            "statvfs_result: Result from statvfs or fstatvfs.\n\nThis object may be accessed either as a tuple of\n  (bsize, frsize, blocks, bfree, bavail, files, ffree, favail, flag, namemax),\nor via the attributes f_bsize, f_frsize, f_blocks, f_bfree, and so on.\n\nSee os.statvfs for more information.",
        ),
        (
            &WAITID_RESULT,
            "waitid_result",
            "posix",
            WAITID_FIELDS,
            5,
            "waitid_result: Result from waitid.\n\nThis object may be accessed either as a tuple of\n  (si_pid, si_uid, si_signo, si_status, si_code),\nor via the attributes si_pid, si_uid, and so on.\n\nSee os.waitid for more information.",
        ),
        (
            &STAT_RESULT,
            "stat_result",
            "os",
            STAT_FIELDS,
            10,
            "stat_result: Result from stat, fstat, or lstat.\n\nThis object may be accessed either as a tuple of\n  (mode, ino, dev, nlink, uid, gid, size, atime, mtime, ctime)\nor via the attributes st_mode, st_ino, st_dev, st_nlink, and so on.\n\nPosix/windows: If your platform supports st_blksize, st_blocks, st_rdev,\nor st_flags, they are available as attributes only.\n\nSee os.stat for more information.",
        ),
        (
            &TERMINAL_SIZE,
            "terminal_size",
            "os",
            TERMINAL_FIELDS,
            2,
            "A tuple of (columns, lines) for holding terminal window size",
        ),
        (
            &TIMES_RESULT,
            "times_result",
            "posix",
            TIMES_FIELDS,
            5,
            "times_result: Result from os.times().\n\nThis object may be accessed either as a tuple of\n  (user, system, children_user, children_system, elapsed),\nor via the attributes user, system, children_user, children_system,\nand elapsed.\n\nSee os.times for more information.",
        ),
        (
            &UNAME_RESULT,
            "uname_result",
            "posix",
            UNAME_FIELDS,
            5,
            "uname_result: Result from os.uname().\n\nThis object may be accessed either as a tuple of\n  (sysname, nodename, release, version, machine),\nor via the attributes sysname, nodename, release, version, and machine.\n\nSee os.uname for more information.",
        ),
    ] {
        let ty = if let Some(ty) = vm.registered_type(key) {
            ty
        } else {
            let ty = structseq::new_type(
                &mut vm.rt,
                &StructSeqSpec {
                    name,
                    module: namespace,
                    doc: Some(doc),
                    fields,
                    n_in_sequence: count,
                    constructible: true,
                },
            )?;
            vm.register_type(key, ty);
            ty
        };
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

/// An instance of the registered record type `key`.
pub(super) fn record(rt: &mut Rt, key: &'static TypeKey, values: &[Value]) -> PyResult<Value> {
    // SAFETY: native module calls always receive the runtime of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(key).expect("posix types installed");
    structseq::new(&mut vm.rt, ty, values)
}

fn stat_result(rt: &mut Rt, stat: &libc::stat) -> PyResult<Value> {
    let mut values = [Value::NONE; STAT_FIELDS.len()];
    values[0] = int::from_i64(rt, i64::from(stat.st_mode))?;
    values[1] = int::from_i128(rt, stat.st_ino as i128)?;
    values[2] = int::from_i128(rt, i128::from(stat.st_dev))?;
    values[3] = int::from_i128(rt, i128::from(stat.st_nlink))?;
    values[4] = int::from_i64(rt, i64::from(stat.st_uid))?;
    values[5] = int::from_i64(rt, i64::from(stat.st_gid))?;
    values[6] = int::from_i64(rt, stat.st_size)?;
    for (index, (seconds, nanos)) in [
        (stat.st_atime, stat.st_atime_nsec),
        (stat.st_mtime, stat.st_mtime_nsec),
        (stat.st_ctime, stat.st_ctime_nsec),
    ]
    .into_iter()
    .enumerate()
    {
        values[7 + index] = int::from_i64(rt, seconds)?;
        values[10 + index] = Value::from_f64(seconds as f64 + nanos as f64 * 1e-9);
        values[13 + index] =
            int::from_i128(rt, i128::from(seconds) * 1_000_000_000 + i128::from(nanos))?;
    }
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`blksize_t` is `i32` on macOS")
    )]
    let block_size = i64::from(stat.st_blksize);
    values[16] = int::from_i64(rt, block_size)?;
    values[17] = int::from_i64(rt, stat.st_blocks as i64)?;
    values[18] = int::from_i128(rt, i128::from(stat.st_rdev))?;
    #[cfg(target_os = "macos")]
    {
        values[19] = int::from_i64(rt, i64::from(stat.st_flags))?;
        values[20] = int::from_i64(rt, i64::from(stat.st_gen))?;
        values[21] =
            Value::from_f64(stat.st_birthtime as f64 + stat.st_birthtime_nsec as f64 * 1e-9);
    }
    record(rt, &STAT_RESULT, &values)
}

/// Fetches a stat result for module calls and cached `DirEntry` queries.
pub(super) fn stat_path(
    rt: &mut Rt,
    value: Value,
    directory: Value,
    follow: Value,
) -> PyResult<Value> {
    stat_impl(rt, value, directory, follow, "stat")
}

fn stat_impl(
    rt: &mut Rt,
    value: Value,
    directory: Value,
    follow: Value,
    function: &str,
) -> PyResult<Value> {
    let source = if function == "lstat" {
        PathOrFd::Path(path(rt, value, function, PathKind::Plain)?)
    } else {
        path_or_fd(rt, value, function)?
    };
    let directory = dir_fd(rt, directory)?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    let filename;
    // CPython's `posix_do_stat` releases the GIL around the call and does not retry `EINTR`.
    let found = if let PathOrFd::Descriptor(descriptor, value) = source {
        if directory != libc::AT_FDCWD {
            return Err(rt.raise(
                Exc::ValueError,
                "stat: can't specify dir_fd without matching path",
            ));
        }
        if !follow {
            return Err(rt.raise(
                Exc::ValueError,
                "stat: cannot use fd and follow_symlinks together",
            ));
        }
        filename = value;
        release::released(rt, || -> Result<libc::stat, libc::c_int> {
            let mut result = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: result is writable stat storage; any descriptor (-1 included, as in
            // CPython 3.15) is passed to fstat.
            release::check(unsafe { libc::fstat(descriptor, result.as_mut_ptr()) })?;
            // SAFETY: a successful fstat initialized all fields of result.
            Ok(unsafe { result.assume_init() })
        })
    } else {
        let PathOrFd::Path(value) = source else {
            unreachable!("descriptor handled above")
        };
        filename = value.value;
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        let resolved = resolve_at(rt, &value.c, directory);
        let name: &CStr = resolved.as_ref();
        release::released(rt, || -> Result<libc::stat, libc::c_int> {
            let mut result = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: path is terminated and result is writable for one stat structure.
            release::check(unsafe {
                libc::fstatat(directory, name.as_ptr(), result.as_mut_ptr(), flags)
            })?;
            // SAFETY: a successful fstatat initialized all fields of result.
            Ok(unsafe { result.assume_init() })
        })
    };
    let result = found.map_err(|errno| os_error(rt, errno, filename, Value::NONE))?;
    stat_result(rt, &result)
}

fn stat(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, directory, follow] = bind(
        rt,
        "stat",
        args,
        names,
        ["path", "dir_fd", "follow_symlinks"],
        1,
        1,
    )?;
    stat_path(rt, value, directory, follow)
}

fn lstat(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, directory] = bind(rt, "lstat", args, names, ["path", "dir_fd"], 1, 1)?;
    stat_impl(rt, value, directory, Value::FALSE, "lstat")
}

fn fstat(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "fstat", args, names, ["fd"], 1, 1)?;
    let descriptor = fd(rt, value)?;
    let result = super::fd::metadata(rt, descriptor)?;
    stat_result(rt, &result)
}

fn get_terminal_size(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = if args.is_empty() {
        libc::STDOUT_FILENO
    } else {
        fd(rt, args[0])?
    };
    let mut result = core::mem::MaybeUninit::<libc::winsize>::uninit();
    // SAFETY: ioctl writes exactly one winsize through this aligned writable pointer.
    let status = unsafe { libc::ioctl(descriptor, libc::TIOCGWINSZ, result.as_mut_ptr()) };
    if status < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // SAFETY: the successful ioctl initialized result.
    let result = unsafe { result.assume_init() };
    let columns = int::from_i64(rt, i64::from(result.ws_col))?;
    let lines = int::from_i64(rt, i64::from(result.ws_row))?;
    record(rt, &TERMINAL_SIZE, &[columns, lines])
}

fn uname(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut result = core::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: result is aligned writable storage for one utsname.
    let status = unsafe { libc::uname(result.as_mut_ptr()) };
    if status < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // SAFETY: successful uname initialized every field and terminated every string.
    let result = unsafe { result.assume_init() };
    let mut values = [Value::NONE; 5];
    for (index, text) in [
        &result.sysname,
        &result.nodename,
        &result.release,
        &result.version,
        &result.machine,
    ]
    .into_iter()
    .enumerate()
    {
        // SAFETY: uname guarantees these fixed arrays contain NUL-terminated strings.
        let data = unsafe { CStr::from_ptr(text.as_ptr()) }.to_bytes();
        values[index] = decode_path(rt, data)?;
    }
    record(rt, &UNAME_RESULT, &values)
}

fn times(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut result = core::mem::MaybeUninit::<libc::tms>::uninit();
    // SAFETY: result is writable aligned storage for one tms.
    let elapsed = unsafe { libc::times(result.as_mut_ptr()) };
    if elapsed == (-1i64) as libc::clock_t {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // SAFETY: successful times initialized all the tms members.
    let result = unsafe { result.assume_init() };
    // SAFETY: _SC_CLK_TCK is a valid sysconf selector.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let values = [
        result.tms_utime,
        result.tms_stime,
        result.tms_cutime,
        result.tms_cstime,
        elapsed,
    ]
    .map(|value| Value::from_f64(value as f64 / ticks));
    record(rt, &TIMES_RESULT, &values)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("stat", NativeFn::Keywords(stat)),
    MethodDef::method("lstat", NativeFn::Keywords(lstat)),
    MethodDef::method("fstat", NativeFn::Keywords(fstat)),
    MethodDef::method(
        "get_terminal_size",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: get_terminal_size,
        },
    ),
    MethodDef::method("uname", NativeFn::NoArgs(uname)),
    MethodDef::method("times", NativeFn::NoArgs(times)),
];
