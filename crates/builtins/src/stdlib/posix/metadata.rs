//! Ownership and flags (`chown` family, `chflags`), `chroot`, special files (`mkfifo`,
//! `mknod`, device numbers), filesystem statistics (`statvfs`) and configuration values
//! (`pathconf`, `confstr`, their name tables), and `sync`.

use super::*;
use crate::stdlib::clinic::{self, Signature};
use crate::stdlib::posixsubprocess::id_converter;
use crate::stdlib::release;

/// Installs the metadata services and the `pathconf_names`/`confstr_names` tables.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    for (name, table) in [
        ("pathconf_names", PATHCONF_NAMES),
        ("confstr_names", CONFSTR_NAMES),
    ] {
        let value = dict::new(&mut vm.rt)?;
        let mapping = Gc::<dict::Dict>::exact(value)
            .ok_or_else(|| crate::stdlib::clinic::internal(&mut vm.rt, name))?;
        for &(key, number) in table {
            let key = string::from_str(&mut vm.rt, key)?;
            let number = int::from_i64(&mut vm.rt, i64::from(number))?;
            dict::setitem(&mut vm.rt, mapping, key, number)?;
        }
        crate::module::add(vm, module, name, value)?;
    }
    Ok(())
}

/// `pathconf_names`: CPython's table, limited to names the platform defines.
#[cfg(target_os = "macos")]
static PATHCONF_NAMES: &[(&str, i32)] = &[
    ("PC_ALLOC_SIZE_MIN", libc::_PC_ALLOC_SIZE_MIN),
    ("PC_ASYNC_IO", libc::_PC_ASYNC_IO),
    ("PC_CHOWN_RESTRICTED", libc::_PC_CHOWN_RESTRICTED),
    ("PC_FILESIZEBITS", libc::_PC_FILESIZEBITS),
    ("PC_LINK_MAX", libc::_PC_LINK_MAX),
    ("PC_MAX_CANON", libc::_PC_MAX_CANON),
    ("PC_MAX_INPUT", libc::_PC_MAX_INPUT),
    ("PC_MIN_HOLE_SIZE", libc::_PC_MIN_HOLE_SIZE),
    ("PC_NAME_MAX", libc::_PC_NAME_MAX),
    ("PC_NO_TRUNC", libc::_PC_NO_TRUNC),
    ("PC_PATH_MAX", libc::_PC_PATH_MAX),
    ("PC_PIPE_BUF", libc::_PC_PIPE_BUF),
    ("PC_PRIO_IO", libc::_PC_PRIO_IO),
    ("PC_REC_INCR_XFER_SIZE", libc::_PC_REC_INCR_XFER_SIZE),
    ("PC_REC_MAX_XFER_SIZE", libc::_PC_REC_MAX_XFER_SIZE),
    ("PC_REC_MIN_XFER_SIZE", libc::_PC_REC_MIN_XFER_SIZE),
    ("PC_REC_XFER_ALIGN", libc::_PC_REC_XFER_ALIGN),
    ("PC_SYMLINK_MAX", libc::_PC_SYMLINK_MAX),
    ("PC_SYNC_IO", libc::_PC_SYNC_IO),
    ("PC_VDISABLE", libc::_PC_VDISABLE),
];
/// `pathconf_names`: CPython's table, limited to names the platform defines.
#[cfg(target_os = "linux")]
static PATHCONF_NAMES: &[(&str, i32)] = &[
    ("PC_ALLOC_SIZE_MIN", libc::_PC_ALLOC_SIZE_MIN),
    ("PC_ASYNC_IO", libc::_PC_ASYNC_IO),
    ("PC_CHOWN_RESTRICTED", libc::_PC_CHOWN_RESTRICTED),
    ("PC_FILESIZEBITS", libc::_PC_FILESIZEBITS),
    ("PC_LINK_MAX", libc::_PC_LINK_MAX),
    ("PC_MAX_CANON", libc::_PC_MAX_CANON),
    ("PC_MAX_INPUT", libc::_PC_MAX_INPUT),
    ("PC_NAME_MAX", libc::_PC_NAME_MAX),
    ("PC_NO_TRUNC", libc::_PC_NO_TRUNC),
    ("PC_PATH_MAX", libc::_PC_PATH_MAX),
    ("PC_PIPE_BUF", libc::_PC_PIPE_BUF),
    ("PC_PRIO_IO", libc::_PC_PRIO_IO),
    ("PC_REC_INCR_XFER_SIZE", libc::_PC_REC_INCR_XFER_SIZE),
    ("PC_REC_MAX_XFER_SIZE", libc::_PC_REC_MAX_XFER_SIZE),
    ("PC_REC_MIN_XFER_SIZE", libc::_PC_REC_MIN_XFER_SIZE),
    ("PC_REC_XFER_ALIGN", libc::_PC_REC_XFER_ALIGN),
    ("PC_SOCK_MAXBUF", libc::_PC_SOCK_MAXBUF),
    ("PC_SYMLINK_MAX", libc::_PC_SYMLINK_MAX),
    ("PC_SYNC_IO", libc::_PC_SYNC_IO),
    ("PC_VDISABLE", libc::_PC_VDISABLE),
];

/// `confstr_names` (macOS: `_CS_PATH` from `libc`, the XBS5 names as `<unistd.h>` numbers
/// them, which `libc` does not bind).
#[cfg(target_os = "macos")]
static CONFSTR_NAMES: &[(&str, i32)] = &[
    ("CS_PATH", libc::_CS_PATH),
    ("CS_XBS5_ILP32_OFF32_CFLAGS", 20),
    ("CS_XBS5_ILP32_OFF32_LDFLAGS", 21),
    ("CS_XBS5_ILP32_OFF32_LIBS", 22),
    ("CS_XBS5_ILP32_OFF32_LINTFLAGS", 23),
    ("CS_XBS5_ILP32_OFFBIG_CFLAGS", 24),
    ("CS_XBS5_ILP32_OFFBIG_LDFLAGS", 25),
    ("CS_XBS5_ILP32_OFFBIG_LIBS", 26),
    ("CS_XBS5_ILP32_OFFBIG_LINTFLAGS", 27),
    ("CS_XBS5_LP64_OFF64_CFLAGS", 28),
    ("CS_XBS5_LP64_OFF64_LDFLAGS", 29),
    ("CS_XBS5_LP64_OFF64_LIBS", 30),
    ("CS_XBS5_LP64_OFF64_LINTFLAGS", 31),
    ("CS_XBS5_LPBIG_OFFBIG_CFLAGS", 32),
    ("CS_XBS5_LPBIG_OFFBIG_LDFLAGS", 33),
    ("CS_XBS5_LPBIG_OFFBIG_LIBS", 34),
    ("CS_XBS5_LPBIG_OFFBIG_LINTFLAGS", 35),
];
/// `confstr_names` with glibc (the LFS names carry `<bits/confname.h>` numbers, which
/// `libc` does not bind).
#[cfg(target_os = "linux")]
static CONFSTR_NAMES: &[(&str, i32)] = &[
    ("CS_GNU_LIBC_VERSION", libc::_CS_GNU_LIBC_VERSION),
    (
        "CS_GNU_LIBPTHREAD_VERSION",
        libc::_CS_GNU_LIBPTHREAD_VERSION,
    ),
    ("CS_LFS64_CFLAGS", 1004),
    ("CS_LFS64_LDFLAGS", 1005),
    ("CS_LFS64_LIBS", 1006),
    ("CS_LFS64_LINTFLAGS", 1007),
    ("CS_LFS_CFLAGS", 1000),
    ("CS_LFS_LDFLAGS", 1001),
    ("CS_LFS_LIBS", 1002),
    ("CS_LFS_LINTFLAGS", 1003),
    ("CS_PATH", libc::_CS_PATH),
    ("CS_XBS5_ILP32_OFF32_CFLAGS", 1100),
    ("CS_XBS5_ILP32_OFF32_LDFLAGS", 1101),
    ("CS_XBS5_ILP32_OFF32_LIBS", 1102),
    ("CS_XBS5_ILP32_OFF32_LINTFLAGS", 1103),
    ("CS_XBS5_ILP32_OFFBIG_CFLAGS", 1104),
    ("CS_XBS5_ILP32_OFFBIG_LDFLAGS", 1105),
    ("CS_XBS5_ILP32_OFFBIG_LIBS", 1106),
    ("CS_XBS5_ILP32_OFFBIG_LINTFLAGS", 1107),
    ("CS_XBS5_LP64_OFF64_CFLAGS", 1108),
    ("CS_XBS5_LP64_OFF64_LDFLAGS", 1109),
    ("CS_XBS5_LP64_OFF64_LIBS", 1110),
    ("CS_XBS5_LP64_OFF64_LINTFLAGS", 1111),
    ("CS_XBS5_LPBIG_OFFBIG_CFLAGS", 1112),
    ("CS_XBS5_LPBIG_OFFBIG_LDFLAGS", 1113),
    ("CS_XBS5_LPBIG_OFFBIG_LIBS", 1114),
    ("CS_XBS5_LPBIG_OFFBIG_LINTFLAGS", 1115),
];

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

/// A configuration name: a key of `table` or an integer (CPython's `conv_confname`).
pub(super) fn configuration_name(
    rt: &mut Rt,
    value: Value,
    table: &[(&str, i32)],
) -> PyResult<i32> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        return table
            .iter()
            .find(|(name, _)| string::code_points(text).eq(name.chars().map(u32::from)))
            .map(|&(_, number)| number)
            .ok_or_else(|| rt.raise(Exc::ValueError, "unrecognized configuration name"));
    }
    if has_index(rt, value) {
        return fd(rt, value);
    }
    Err(rt.raise(
        Exc::TypeError,
        "configuration names must be strings or integers",
    ))
}

/// A uid/gid as the audit hook sees it (CPython's `I` format: unsigned).
fn audit_id(rt: &mut Rt, id: u32) -> PyResult<Value> {
    int::from_i64(rt, i64::from(id))
}

/// The `os.chown` audit event.
fn audit_chown(rt: &mut Rt, target: Value, uid: u32, gid: u32, directory: i32) -> PyResult<()> {
    let uid = audit_id(rt, uid)?;
    let gid = audit_id(rt, gid)?;
    let directory = small(i64::from(if directory == libc::AT_FDCWD {
        -1
    } else {
        directory
    }));
    audit(rt, "os.chown", &[target, uid, gid, directory])
}

fn chown(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, uid, gid, directory, follow] = bind(
        rt,
        "chown",
        args,
        names,
        ["path", "uid", "gid", "dir_fd", "follow_symlinks"],
        3,
        3,
    )?;
    let source = path_or_fd(rt, value, "chown")?;
    let uid = id_converter(rt, uid, "uid")?;
    let gid = id_converter(rt, gid, "gid")?;
    let directory = dir_fd(rt, directory)?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    if let PathOrFd::Descriptor(..) = source {
        if directory != libc::AT_FDCWD {
            return Err(rt.raise(Exc::ValueError, "chown: can't specify both dir_fd and fd"));
        }
        if !follow {
            return Err(rt.raise(
                Exc::ValueError,
                "chown: cannot use fd and follow_symlinks together",
            ));
        }
    }
    let target = match &source {
        PathOrFd::Path(path) => path.value,
        PathOrFd::Descriptor(_, value) => *value,
    };
    audit_chown(rt, target, uid, gid, directory)?;
    let result = match &source {
        // SAFETY: scalar arguments.
        PathOrFd::Descriptor(descriptor, _) => unsafe { libc::fchown(*descriptor, uid, gid) },
        PathOrFd::Path(path) if !follow && directory == libc::AT_FDCWD => {
            let resolved = resolve_at(rt, &path.c, directory);
            // SAFETY: the path is NUL-terminated.
            unsafe { libc::lchown(resolved.as_ptr(), uid, gid) }
        }
        PathOrFd::Path(path) => {
            let resolved = resolve_at(rt, &path.c, directory);
            // SAFETY: the path is NUL-terminated; the other arguments are scalars.
            unsafe {
                libc::fchownat(
                    directory,
                    resolved.as_ptr(),
                    uid,
                    gid,
                    if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW },
                )
            }
        }
    };
    status(rt, result, target, Value::NONE)
}

fn fchown(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, uid, gid] = bind(rt, "fchown", args, names, ["fd", "uid", "gid"], 3, 3)?;
    let descriptor = fd(rt, descriptor)?;
    let uid = id_converter(rt, uid, "uid")?;
    let gid = id_converter(rt, gid, "gid")?;
    audit_chown(rt, small(i64::from(descriptor)), uid, gid, libc::AT_FDCWD)?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::fchown(descriptor, uid, gid) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn lchown(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, uid, gid] = bind(rt, "lchown", args, names, ["path", "uid", "gid"], 3, 3)?;
    let value = path(rt, value, "lchown", PathKind::Plain)?;
    let uid = id_converter(rt, uid, "uid")?;
    let gid = id_converter(rt, gid, "gid")?;
    audit_chown(rt, value.value, uid, gid, libc::AT_FDCWD)?;
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
    // SAFETY: the path is NUL-terminated.
    let result = unsafe { libc::lchown(resolved.as_ptr(), uid, gid) };
    status(rt, result, value.value, Value::NONE)
}

/// `unsigned long` flags (`bitwise=True`): an int, reduced modulo the C type.
#[cfg(target_os = "macos")]
fn flags_arg(rt: &mut Rt, value: Value, function: &str) -> PyResult<u32> {
    if !value.is_int_or_bool() && !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() argument 'flags' must be int, not {}",
                crate::stdlib::clinic::argument_type(rt, value)
            ),
        ));
    }
    clinic::u32_mask(rt, value, 0)
}

#[cfg(target_os = "macos")]
fn chflags(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, flags, follow] = bind(
        rt,
        "chflags",
        args,
        names,
        ["path", "flags", "follow_symlinks"],
        2,
        3,
    )?;
    let value = path(rt, value, "chflags", PathKind::Plain)?;
    let flags = flags_arg(rt, flags, "chflags")?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    let audit_flags = int::from_i64(rt, i64::from(flags))?;
    audit(rt, "os.chflags", &[value.value, audit_flags])?;
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
    // SAFETY: the path is NUL-terminated.
    let result = unsafe {
        if follow {
            libc::chflags(resolved.as_ptr(), flags)
        } else {
            libc::lchflags(resolved.as_ptr(), flags)
        }
    };
    status(rt, result, value.value, Value::NONE)
}

#[cfg(target_os = "macos")]
fn lchflags(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, flags] = bind(rt, "lchflags", args, names, ["path", "flags"], 2, 2)?;
    let value = path(rt, value, "lchflags", PathKind::Plain)?;
    let flags = flags_arg(rt, flags, "lchflags")?;
    let audit_flags = int::from_i64(rt, i64::from(flags))?;
    audit(rt, "os.chflags", &[value.value, audit_flags])?;
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
    // SAFETY: the path is NUL-terminated.
    let result = unsafe { libc::lchflags(resolved.as_ptr(), flags) };
    status(rt, result, value.value, Value::NONE)
}

fn chroot(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "chroot", args, names, ["path"], 1, 1)?;
    let value = path(rt, value, "chroot", PathKind::Plain)?;
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
    // SAFETY: the path is NUL-terminated.
    let result = unsafe { libc::chroot(resolved.as_ptr()) };
    status(rt, result, value.value, Value::NONE)
}

fn mkfifo(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, mode, directory] =
        bind(rt, "mkfifo", args, names, ["path", "mode", "dir_fd"], 1, 2)?;
    let value = path(rt, value, "mkfifo", PathKind::Plain)?;
    let mode = fd(rt, default(mode, small(0o666)))?;
    let directory = dir_fd(rt, directory)?;
    let resolved = resolve_at(rt, &value.c, directory);
    let name: &CStr = resolved.as_ref();
    // PEP 475 with the GIL released, as CPython does.
    let result = release::syscall(rt, || {
        // SAFETY: the path is NUL-terminated.
        release::check(unsafe { libc::mkfifoat(directory, name.as_ptr(), mode as libc::mode_t) })
    })?;
    // CPython's `posix_error()`: no filename.
    super::descriptors::released_status(rt, result, Value::NONE, Value::NONE)
}

/// `NODEV`, the one negative device number `_Py_Dev_Converter` accepts.
const NODEV: libc::dev_t = !0;

/// `_Py_Dev_Converter`: a non-negative int that fits `dev_t`, or `-1` (`NODEV`).
fn device_arg(rt: &mut Rt, value: Value) -> PyResult<libc::dev_t> {
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        if int::to_i64(value) == Some(-1) {
            return Ok(NODEV);
        }
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    let Ok(number) = u64::try_from(int::to_big(value)) else {
        return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
    };
    let device = number as libc::dev_t;
    // C's `(unsigned long long)(dev_t)result != result`.
    if device as i64 as u64 != number {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C dev_t",
        ));
    }
    Ok(device)
}

/// `_PyLong_FromDev`: the device number as an unsigned long long.
fn device_value(rt: &mut Rt, device: libc::dev_t) -> PyResult<Value> {
    // `_PyLong_FromDev`: `NODEV` is -1, every other device unsigned.
    if device == NODEV {
        return int::from_i64(rt, -1);
    }
    int::from_i128(rt, i128::from(device as i64 as u64))
}

fn mknod(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, mode, device, directory] = bind(
        rt,
        "mknod",
        args,
        names,
        ["path", "mode", "device", "dir_fd"],
        1,
        3,
    )?;
    let value = path(rt, value, "mknod", PathKind::Plain)?;
    let mode = fd(rt, default(mode, small(0o600)))?;
    let device = device_arg(rt, default(device, small(0)))?;
    let directory = dir_fd(rt, directory)?;
    let resolved = resolve_at(rt, &value.c, directory);
    let name: &CStr = resolved.as_ref();
    // PEP 475 with the GIL released, as CPython does.
    let result = release::syscall(rt, || {
        // SAFETY: the path is NUL-terminated.
        release::check(unsafe {
            libc::mknodat(directory, name.as_ptr(), mode as libc::mode_t, device)
        })
    })?;
    super::descriptors::released_status(rt, result, Value::NONE, Value::NONE)
}

static MAJOR: Signature = Signature {
    name: "major",
    qualified: "posix.major",
    params: &["device"],
    positional_only: 1,
    positional: 1,
    required: 1,
};
static MINOR: Signature = Signature {
    name: "minor",
    qualified: "posix.minor",
    params: &["device"],
    positional_only: 1,
    positional: 1,
    required: 1,
};
static MAKEDEV: Signature = Signature {
    name: "makedev",
    qualified: "posix.makedev",
    params: &["major", "minor"],
    positional_only: 2,
    positional: 2,
    required: 2,
};

#[cfg(target_os = "macos")]
const fn major_of(device: libc::dev_t) -> i64 {
    ((device as u32 >> 24) & 0xff) as i64
}
#[cfg(target_os = "macos")]
const fn minor_of(device: libc::dev_t) -> i64 {
    (device & 0x00ff_ffff) as i64
}
#[cfg(target_os = "macos")]
const fn make_device(major: libc::dev_t, minor: libc::dev_t) -> libc::dev_t {
    (major << 24) | minor
}
/// A major or minor number as CPython returns it: `(unsigned int)NODEV` becomes -1.
#[cfg(target_os = "linux")]
fn device_part(part: libc::c_uint) -> i64 {
    if part == libc::c_uint::MAX {
        -1
    } else {
        i64::from(part)
    }
}
#[cfg(target_os = "linux")]
fn major_of(device: libc::dev_t) -> i64 {
    device_part(libc::major(device))
}
#[cfg(target_os = "linux")]
fn minor_of(device: libc::dev_t) -> i64 {
    device_part(libc::minor(device))
}
#[cfg(target_os = "linux")]
const fn make_device(major: libc::dev_t, minor: libc::dev_t) -> libc::dev_t {
    libc::makedev(major as u32, minor as u32)
}

fn major(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [device] = clinic::bind(rt, &MAJOR, args, names)?;
    let device = device_arg(rt, device)?;
    int::from_i64(rt, major_of(device))
}

fn minor(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [device] = clinic::bind(rt, &MINOR, args, names)?;
    let device = device_arg(rt, device)?;
    int::from_i64(rt, minor_of(device))
}

fn makedev(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [major, minor] = clinic::bind(rt, &MAKEDEV, args, names)?;
    let major = device_part_arg(rt, major)?;
    let minor = device_part_arg(rt, minor)?;
    device_value(rt, make_device(major, minor))
}

/// A `makedev` argument: a device number that, on Linux, fits a C `unsigned int` unless it is
/// `NODEV` (CPython's `major_minor_conv`).
fn device_part_arg(rt: &mut Rt, value: Value) -> PyResult<libc::dev_t> {
    let part = device_arg(rt, value)?;
    #[cfg(target_os = "linux")]
    if part != NODEV && part > libc::dev_t::from(libc::c_uint::MAX) {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C unsigned int",
        ));
    }
    Ok(part)
}

/// `os.statvfs_result` for one `statvfs` structure.
fn statvfs_result(rt: &mut Rt, info: &libc::statvfs) -> PyResult<Value> {
    let fields = [
        info.f_bsize as i128,
        info.f_frsize as i128,
        info.f_blocks as i128,
        info.f_bfree as i128,
        info.f_bavail as i128,
        info.f_files as i128,
        info.f_ffree as i128,
        info.f_favail as i128,
        info.f_flag as i128,
        info.f_namemax as i128,
        info.f_fsid as i128,
    ];
    let mut values = [Value::NONE; 11];
    for (slot, field) in values.iter_mut().zip(fields) {
        *slot = int::from_i128(rt, field)?;
    }
    super::records::record(rt, &super::records::STATVFS_RESULT, &values)
}

fn statvfs(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "statvfs", args, names, ["path"], 1, 1)?;
    let source = path_or_fd(rt, value, "statvfs")?;
    let resolved = match &source {
        PathOrFd::Path(path) => Some(resolve_at(rt, &path.c, libc::AT_FDCWD).into_owned()),
        PathOrFd::Descriptor(..) => None,
    };
    let (descriptor, name): (i32, Option<&CStr>) = match &source {
        PathOrFd::Descriptor(descriptor, _) => (*descriptor, None),
        PathOrFd::Path(_) => (-1, resolved.as_deref()),
    };
    // PEP 475 with the GIL released, as CPython does.
    let found = release::syscall(rt, || {
        // SAFETY: an all-zero statvfs is valid output storage.
        let mut info: libc::statvfs = unsafe { core::mem::zeroed() };
        // SAFETY: `info` is writable; the path is NUL-terminated.
        let result = unsafe {
            match name {
                None => libc::fstatvfs(descriptor, &raw mut info),
                Some(name) => libc::statvfs(name.as_ptr(), &raw mut info),
            }
        };
        release::check(result).map(|_| info)
    })?;
    let info = found.map_err(|error| {
        let filename = match &source {
            PathOrFd::Path(path) => path.value,
            PathOrFd::Descriptor(_, value) => *value,
        };
        os_error(rt, error, filename, Value::NONE)
    })?;
    statvfs_result(rt, &info)
}

fn fstatvfs(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let descriptor = fd(rt, value)?;
    // PEP 475 with the GIL released, as CPython does.
    let found = release::syscall(rt, || {
        // SAFETY: an all-zero statvfs is valid output storage.
        let mut info: libc::statvfs = unsafe { core::mem::zeroed() };
        // SAFETY: `info` is writable.
        release::check(unsafe { libc::fstatvfs(descriptor, &raw mut info) }).map(|_| info)
    })?;
    let info = found.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))?;
    statvfs_result(rt, &info)
}

fn pathconf(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, name] = bind(rt, "pathconf", args, names, ["path", "name"], 2, 2)?;
    let source = path_or_fd(rt, value, "pathconf")?;
    let name = configuration_name(rt, name, PATHCONF_NAMES)?;
    super::descriptors::clear_errno();
    // SAFETY: the path is NUL-terminated.
    let limit = match &source {
        // SAFETY: scalar descriptor and config name.
        PathOrFd::Descriptor(descriptor, _) => unsafe { libc::fpathconf(*descriptor, name) },
        PathOrFd::Path(path) => {
            let resolved = resolve_at(rt, &path.c, libc::AT_FDCWD);
            // SAFETY: the path is NUL-terminated.
            unsafe { libc::pathconf(resolved.as_ptr(), name) }
        }
    };
    if limit == -1 && errno() != 0 {
        let filename = match &source {
            PathOrFd::Path(path) => path.value,
            PathOrFd::Descriptor(_, value) => *value,
        };
        return Err(last_error(rt, filename, Value::NONE));
    }
    int::from_i64(rt, limit)
}

static FPATHCONF: Signature = Signature {
    name: "fpathconf",
    qualified: "posix.fpathconf",
    params: &["fd", "name"],
    positional_only: 2,
    positional: 2,
    required: 2,
};

fn fpathconf(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, name] = clinic::bind(rt, &FPATHCONF, args, names)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    let name = configuration_name(rt, name, PATHCONF_NAMES)?;
    super::descriptors::clear_errno();
    // SAFETY: scalar arguments.
    let limit = unsafe { libc::fpathconf(descriptor, name) };
    if limit == -1 && errno() != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, limit)
}

fn confstr(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    let name = configuration_name(rt, name, CONFSTR_NAMES)?;
    let mut buffer = vec![0_u8; 256];
    loop {
        super::descriptors::clear_errno();
        // SAFETY: the buffer is writable for its length.
        let length = unsafe { libc::confstr(name, buffer.as_mut_ptr().cast(), buffer.len()) };
        if length == 0 {
            if errno() != 0 {
                return Err(last_error(rt, Value::NONE, Value::NONE));
            }
            return Ok(Value::NONE);
        }
        if length > buffer.len() {
            buffer.resize(length, 0);
            continue;
        }
        return decode_path(rt, &buffer[..length - 1]);
    }
}

fn sync(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // CPython releases the GIL: sync may wait for the disks.
    release::released(rt, || {
        // SAFETY: no arguments; sync cannot fail.
        unsafe { libc::sync() };
    });
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("chown", NativeFn::Keywords(chown)),
    MethodDef::method("fchown", NativeFn::Keywords(fchown)),
    MethodDef::method("lchown", NativeFn::Keywords(lchown)),
    #[cfg(target_os = "macos")]
    MethodDef::method("chflags", NativeFn::Keywords(chflags)),
    #[cfg(target_os = "macos")]
    MethodDef::method("lchflags", NativeFn::Keywords(lchflags)),
    MethodDef::method("chroot", NativeFn::Keywords(chroot)),
    MethodDef::method("mkfifo", NativeFn::Keywords(mkfifo)),
    MethodDef::method("mknod", NativeFn::Keywords(mknod)),
    MethodDef::method("major", NativeFn::Keywords(major)),
    MethodDef::method("minor", NativeFn::Keywords(minor)),
    MethodDef::method("makedev", NativeFn::Keywords(makedev)),
    MethodDef::method("statvfs", NativeFn::Keywords(statvfs)),
    MethodDef::method("fstatvfs", NativeFn::OneArg(fstatvfs)),
    MethodDef::method("pathconf", NativeFn::Keywords(pathconf)),
    MethodDef::method("fpathconf", NativeFn::Keywords(fpathconf)),
    MethodDef::method("confstr", NativeFn::OneArg(confstr)),
    MethodDef::method("sync", NativeFn::NoArgs(sync)),
];
