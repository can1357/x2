//! Linux-only `posix` services: `pipe2`, `eventfd`, `timerfd`, `memfd_create`, `splice`,
//! `copy_file_range`, `fdatasync`, `posix_fallocate`/`posix_fadvise`, extended attributes,
//! CPU affinity, scheduling policy and parameters, `pidfd_open`, `getrandom`, namespaces
//! (`unshare`, `setns`) and `_clearenv`.

use super::*;
use crate::stdlib::clinic::{self, Signature};
use crate::stdlib::release;

/// Largest extended-attribute value the kernel accepts (`XATTR_SIZE_MAX` in `linux/limits.h`).
const XATTR_SIZE_MAX: usize = 65536;

/// Installs the Linux services.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

const fn positional(
    name: &'static str,
    qualified: &'static str,
    params: &'static [&'static str],
    required: usize,
) -> Signature {
    Signature {
        name,
        qualified,
        params,
        positional_only: params.len(),
        positional: params.len(),
        required,
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Retries an interrupted call after signal handlers (PEP 475); `-1` is the failure.
fn retry<T: PartialEq + From<i8> + Copy>(rt: &mut Rt, mut call: impl FnMut() -> T) -> PyResult<T> {
    loop {
        let result = call();
        if result != T::from(-1) {
            return Ok(result);
        }
        let error = errno();
        if error != libc::EINTR {
            return Err(os_error(rt, error, Value::NONE, Value::NONE));
        }
        // SAFETY: native calls run on their VmThread's runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
    }
}

/// [`retry`] with the GIL released (PEP 475's loop around a blocking call).
fn released_retry<T: PartialEq + From<i8> + Copy + Send>(
    rt: &mut Rt,
    mut call: impl FnMut() -> T + Send,
) -> PyResult<T> {
    let result = release::syscall(rt, || {
        let result = call();
        if result == T::from(-1) {
            Err(release::errno())
        } else {
            Ok(result)
        }
    })?;
    result.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))
}

/// Runs a call that returns `-1` on failure once with the GIL released; `EINTR` is raised
/// like any other error, as CPython does for the `eventfd` calls.
fn released_once<T: PartialEq + From<i8> + Copy + Send>(
    rt: &mut Rt,
    call: impl FnOnce() -> T + Send,
) -> PyResult<T> {
    let result = release::released(rt, || {
        let result = call();
        if result == T::from(-1) {
            Err(release::errno())
        } else {
            Ok(result)
        }
    });
    result.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))
}

fn descriptor_value(rt: &mut Rt, descriptor: libc::c_int) -> PyResult<Value> {
    int::from_i64(rt, i64::from(descriptor))
}

static PIPE2: Signature = positional("pipe2", "posix.pipe2", &["flags"], 1);

fn pipe2(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [flags] = clinic::bind(rt, &PIPE2, args, names)?;
    let flags = fd(rt, flags)?;
    let mut descriptors = [0; 2];
    // SAFETY: two writable descriptors.
    if unsafe { libc::pipe2(descriptors.as_mut_ptr(), flags) } != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    let read = descriptor_value(rt, descriptors[0])?;
    let write = descriptor_value(rt, descriptors[1])?;
    tuple::from_slice(rt, &[read, write])
}

fn eventfd(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [initial, flags] = bind(rt, "eventfd", args, names, ["initval", "flags"], 1, 2)?;
    let initial = clinic::u32_mask(rt, initial, 0)?;
    let flags = clinic::c_int(rt, flags, libc::EFD_CLOEXEC)?;
    // SAFETY: scalar arguments.
    let descriptor = released_once(rt, || unsafe { libc::eventfd(initial, flags) })?;
    descriptor_value(rt, descriptor)
}

fn eventfd_read(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor] = bind(rt, "eventfd_read", args, names, ["fd"], 1, 1)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    let mut value: libc::eventfd_t = 0;
    // Blocks until another thread or process writes the counter.
    // SAFETY: `value` is writable.
    released_once(rt, || unsafe {
        libc::eventfd_read(descriptor, &raw mut value)
    })?;
    int::from_i128(rt, i128::from(value))
}

fn eventfd_write(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, value] = bind(rt, "eventfd_write", args, names, ["fd", "value"], 2, 2)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    let value = number::index(rt, value)?;
    let value = u64::try_from(int::to_big(value)).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C unsigned long long",
        )
    })?;
    // SAFETY: scalar arguments.
    released_once(rt, || unsafe { libc::eventfd_write(descriptor, value) })?;
    Ok(Value::NONE)
}

static TIMERFD_CREATE: Signature = Signature {
    name: "timerfd_create",
    qualified: "posix.timerfd_create",
    params: &["clockid", "flags"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn timerfd_create(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [clock, flags] = clinic::bind(rt, &TIMERFD_CREATE, args, names)?;
    let clock = fd(rt, clock)?;
    // CPython's descriptors are non-inheritable (PEP 446): `TFD_CLOEXEC` is always added.
    let flags = clinic::c_int(rt, flags, 0)? | libc::TFD_CLOEXEC;
    // SAFETY: scalar arguments.
    let descriptor = unsafe { libc::timerfd_create(clock, flags) };
    if descriptor < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    descriptor_value(rt, descriptor)
}

static TIMERFD_SETTIME: Signature = Signature {
    name: "timerfd_settime",
    qualified: "posix.timerfd_settime",
    params: &["fd", "flags", "initial", "interval"],
    positional_only: 1,
    positional: 1,
    required: 1,
};
static TIMERFD_SETTIME_NS: Signature = Signature {
    name: "timerfd_settime_ns",
    qualified: "posix.timerfd_settime_ns",
    params: &["fd", "flags", "initial", "interval"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

/// A timer value: seconds as a float (`Value` float or int), or nanoseconds.
fn timer_spec(
    rt: &mut Rt,
    value: Value,
    nanoseconds: bool,
    name: &str,
) -> PyResult<libc::timespec> {
    let total: i128 = if value.is_missing() {
        0
    } else if nanoseconds {
        let value = number::index(rt, value)?;
        i64::try_from(int::to_big(value))
            .map(i128::from)
            .map_err(|_| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C long",
                )
            })?
    } else {
        let seconds = number::as_f64(rt, value)?;
        if !seconds.is_finite() {
            return Err(rt.raise(Exc::ValueError, format!("{name} must be finite")));
        }
        (seconds * 1e9).round() as i128
    };
    // A negative time reaches the kernel, which rejects it with EINVAL, as in CPython.
    Ok(libc::timespec {
        tv_sec: total.div_euclid(1_000_000_000) as libc::time_t,
        tv_nsec: total.rem_euclid(1_000_000_000) as libc::c_long,
    })
}

fn timer_result(rt: &mut Rt, spec: &libc::itimerspec, nanoseconds: bool) -> PyResult<Value> {
    let mut values = [Value::NONE; 2];
    for (slot, time) in values.iter_mut().zip([spec.it_value, spec.it_interval]) {
        let total = i128::from(time.tv_sec) * 1_000_000_000 + i128::from(time.tv_nsec);
        *slot = if nanoseconds {
            int::from_i128(rt, total)?
        } else {
            Value::from_f64(time.tv_sec as f64 + time.tv_nsec as f64 * 1e-9)
        };
    }
    tuple::from_slice(rt, &values)
}

fn settime(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    signature: &Signature,
    nanoseconds: bool,
) -> PyResult<Value> {
    let [descriptor, flags, initial, interval] = clinic::bind(rt, signature, args, names)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    let flags = clinic::c_int(rt, flags, 0)?;
    let new = libc::itimerspec {
        it_value: timer_spec(rt, initial, nanoseconds, "initial")?,
        it_interval: timer_spec(rt, interval, nanoseconds, "interval")?,
    };
    // SAFETY: an all-zero itimerspec is valid output storage.
    let mut old: libc::itimerspec = unsafe { core::mem::zeroed() };
    // SAFETY: both specs are valid.
    if unsafe { libc::timerfd_settime(descriptor, flags, &raw const new, &raw mut old) } < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    timer_result(rt, &old, nanoseconds)
}

fn timerfd_settime(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    settime(rt, args, names, &TIMERFD_SETTIME, false)
}

fn timerfd_settime_ns(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    settime(rt, args, names, &TIMERFD_SETTIME_NS, true)
}

fn gettime(rt: &mut Rt, descriptor: Value, nanoseconds: bool) -> PyResult<Value> {
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    // SAFETY: an all-zero itimerspec is valid output storage.
    let mut current: libc::itimerspec = unsafe { core::mem::zeroed() };
    // SAFETY: `current` is writable.
    if unsafe { libc::timerfd_gettime(descriptor, &raw mut current) } < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    timer_result(rt, &current, nanoseconds)
}

fn timerfd_gettime(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    gettime(rt, descriptor, false)
}

fn timerfd_gettime_ns(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    gettime(rt, descriptor, true)
}

fn memfd_create(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [name, flags] = bind(rt, "memfd_create", args, names, ["name", "flags"], 1, 2)?;
    let name = crate::stdlib::posix::fd::fs_path(rt, name)?;
    let flags = clinic::u32_mask(rt, flags, libc::MFD_CLOEXEC)?;
    // SAFETY: the name is NUL-terminated.
    let descriptor = unsafe { libc::memfd_create(name.as_ptr(), flags) };
    if descriptor < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    descriptor_value(rt, descriptor)
}

/// An optional `off_t` offset (`None` uses the file position).
fn optional_offset(rt: &mut Rt, value: Value) -> PyResult<Option<libc::loff_t>> {
    if value.is_missing() || value.is_none() {
        return Ok(None);
    }
    Ok(Some(index_i64(rt, value, "C long")?))
}

fn offset_pointer(offset: &mut Option<libc::loff_t>) -> *mut libc::loff_t {
    offset
        .as_mut()
        .map_or(core::ptr::null_mut(), core::ptr::from_mut)
}

fn splice(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, target, count, source_offset, target_offset, flags] = bind(
        rt,
        "splice",
        args,
        names,
        ["src", "dst", "count", "offset_src", "offset_dst", "flags"],
        3,
        6,
    )?;
    let source = fd(rt, source)?;
    let target = fd(rt, target)?;
    let count = index_i64(rt, count, "C ssize_t")?;
    // Argument Clinic's `Py_ssize_t(allow_negative=False)` (CPython 3.15).
    if count < 0 {
        return Err(rt.raise(Exc::ValueError, "count cannot be negative"));
    }
    let count = count as usize;
    let mut source_offset = optional_offset(rt, source_offset)?;
    let mut target_offset = optional_offset(rt, target_offset)?;
    let flags = clinic::u32_mask(rt, flags, 0)?;
    let moved = released_retry(rt, || {
        // SAFETY: the offsets are null or live off_t values.
        unsafe {
            libc::splice(
                source,
                offset_pointer(&mut source_offset),
                target,
                offset_pointer(&mut target_offset),
                count,
                flags,
            )
        }
    })?;
    int::from_i64(rt, moved as i64)
}

fn copy_file_range(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, target, count, source_offset, target_offset] = bind(
        rt,
        "copy_file_range",
        args,
        names,
        ["src", "dst", "count", "offset_src", "offset_dst"],
        3,
        5,
    )?;
    let source = fd(rt, source)?;
    let target = fd(rt, target)?;
    let count = index_i64(rt, count, "C ssize_t")?;
    if count < 0 {
        return Err(rt.raise(Exc::ValueError, "count cannot be negative"));
    }
    let mut source_offset = optional_offset(rt, source_offset)?;
    let mut target_offset = optional_offset(rt, target_offset)?;
    let copied = released_retry(rt, || {
        // SAFETY: the offsets are null or live off_t values.
        unsafe {
            libc::copy_file_range(
                source,
                offset_pointer(&mut source_offset),
                target,
                offset_pointer(&mut target_offset),
                count as usize,
                0,
            )
        }
    })?;
    int::from_i64(rt, copied as i64)
}

fn fdatasync(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor] = bind(rt, "fdatasync", args, names, ["fd"], 1, 1)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    // SAFETY: scalar argument.
    released_retry(rt, || unsafe { libc::fdatasync(descriptor) })?;
    Ok(Value::NONE)
}

static FALLOCATE: Signature = positional(
    "posix_fallocate",
    "posix.posix_fallocate",
    &["fd", "offset", "len"],
    3,
);
static FADVISE: Signature = positional(
    "posix_fadvise",
    "posix.posix_fadvise",
    &["fd", "offset", "len", "advice"],
    4,
);

/// Runs a call that returns its error number (`0` on success) with the GIL released,
/// retrying `EINTR` after signal handlers (PEP 475).
fn retry_status(rt: &mut Rt, mut call: impl FnMut() -> libc::c_int + Send) -> PyResult<Value> {
    let result = release::syscall(rt, || match call() {
        0 => Ok(()),
        error => Err(error),
    })?;
    match result {
        Ok(()) => Ok(Value::NONE),
        Err(error) => Err(os_error(rt, error, Value::NONE, Value::NONE)),
    }
}

fn posix_fallocate(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, offset, length] = clinic::bind(rt, &FALLOCATE, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let offset = index_i64(rt, offset, "C long")?;
    let length = index_i64(rt, length, "C long")?;
    // SAFETY: scalar arguments.
    retry_status(rt, || unsafe {
        libc::posix_fallocate(descriptor, offset, length)
    })
}

fn posix_fadvise(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, offset, length, advice] = clinic::bind(rt, &FADVISE, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let offset = index_i64(rt, offset, "C long")?;
    let length = index_i64(rt, length, "C long")?;
    let advice = fd(rt, advice)?;
    // SAFETY: scalar arguments.
    retry_status(rt, || unsafe {
        libc::posix_fadvise(descriptor, offset, length, advice)
    })
}

/// The `follow_symlinks` keyword of the xattr functions.
fn follow(rt: &mut Rt, value: Value) -> PyResult<bool> {
    number::truthy(rt, default(value, Value::TRUE))
}

/// Rejects `follow_symlinks=False` with a descriptor, as CPython does.
fn check_descriptor(rt: &mut Rt, source: &PathOrFd, follow: bool, function: &str) -> PyResult<()> {
    if matches!(source, PathOrFd::Descriptor(..)) && !follow {
        return Err(rt.raise(
            Exc::ValueError,
            format!("{function}: cannot use fd and follow_symlinks together"),
        ));
    }
    Ok(())
}

const fn source_value(source: &PathOrFd) -> Value {
    match source {
        PathOrFd::Path(path) => path.value,
        PathOrFd::Descriptor(_, value) => *value,
    }
}

fn attribute_name(rt: &mut Rt, value: Value, function: &str) -> PyResult<std::ffi::CString> {
    Ok(path_named(rt, value, function, "attribute", PathKind::Plain)?.c)
}

fn getxattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, attribute, follow_symlinks] = bind(
        rt,
        "getxattr",
        args,
        names,
        ["path", "attribute", "follow_symlinks"],
        2,
        2,
    )?;
    let source = path_or_fd(rt, value, "getxattr")?;
    let attribute_value = attribute;
    let attribute = attribute_name(rt, attribute, "getxattr")?;
    let follow = follow(rt, follow_symlinks)?;
    check_descriptor(rt, &source, follow, "getxattr")?;
    audit(rt, "os.getxattr", &[source_value(&source), attribute_value])?;
    let resolved = match &source {
        PathOrFd::Path(path) => Some(resolve_at(rt, &path.c, libc::AT_FDCWD).into_owned()),
        PathOrFd::Descriptor(..) => None,
    };
    let mut size = 128_usize;
    loop {
        let mut buffer = vec![0_u8; size];
        // SAFETY: the buffer is writable for `size` bytes; the names are terminated.
        let result = unsafe {
            match &source {
                PathOrFd::Descriptor(descriptor, _) => libc::fgetxattr(
                    *descriptor,
                    attribute.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    size,
                ),
                PathOrFd::Path(_) if follow => libc::getxattr(
                    resolved.as_deref().expect("resolved path").as_ptr(),
                    attribute.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    size,
                ),
                PathOrFd::Path(_) => libc::lgetxattr(
                    resolved.as_deref().expect("resolved path").as_ptr(),
                    attribute.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    size,
                ),
            }
        };
        if result >= 0 {
            buffer.truncate(result as usize);
            return bytes::from_bytes(rt, &buffer);
        }
        let error = errno();
        if error == libc::ERANGE && size < XATTR_SIZE_MAX {
            size = (size * 2).min(XATTR_SIZE_MAX);
            continue;
        }
        return Err(os_error(rt, error, source_value(&source), Value::NONE));
    }
}

fn setxattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, attribute, content, flags, follow_symlinks] = bind(
        rt,
        "setxattr",
        args,
        names,
        ["path", "attribute", "value", "flags", "follow_symlinks"],
        3,
        4,
    )?;
    let source = path_or_fd(rt, value, "setxattr")?;
    let attribute_value = attribute;
    let attribute = attribute_name(rt, attribute, "setxattr")?;
    let data = objects::buffer::to_vec(rt, content)?;
    let flags = clinic::c_int(rt, flags, 0)?;
    let follow = follow(rt, follow_symlinks)?;
    check_descriptor(rt, &source, follow, "setxattr")?;
    let audit_flags = int::from_i64(rt, i64::from(flags))?;
    audit(
        rt,
        "os.setxattr",
        &[source_value(&source), attribute_value, content, audit_flags],
    )?;
    let resolved = match &source {
        PathOrFd::Path(path) => Some(resolve_at(rt, &path.c, libc::AT_FDCWD).into_owned()),
        PathOrFd::Descriptor(..) => None,
    };
    // SAFETY: the data is readable for its length; the names are terminated.
    let result = unsafe {
        match &source {
            PathOrFd::Descriptor(descriptor, _) => libc::fsetxattr(
                *descriptor,
                attribute.as_ptr(),
                data.as_ptr().cast(),
                data.len(),
                flags,
            ),
            PathOrFd::Path(_) if follow => libc::setxattr(
                resolved.as_deref().expect("resolved path").as_ptr(),
                attribute.as_ptr(),
                data.as_ptr().cast(),
                data.len(),
                flags,
            ),
            PathOrFd::Path(_) => libc::lsetxattr(
                resolved.as_deref().expect("resolved path").as_ptr(),
                attribute.as_ptr(),
                data.as_ptr().cast(),
                data.len(),
                flags,
            ),
        }
    };
    status(rt, result, source_value(&source), Value::NONE)
}

fn removexattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, attribute, follow_symlinks] = bind(
        rt,
        "removexattr",
        args,
        names,
        ["path", "attribute", "follow_symlinks"],
        2,
        2,
    )?;
    let source = path_or_fd(rt, value, "removexattr")?;
    let attribute_value = attribute;
    let attribute = attribute_name(rt, attribute, "removexattr")?;
    let follow = follow(rt, follow_symlinks)?;
    check_descriptor(rt, &source, follow, "removexattr")?;
    audit(
        rt,
        "os.removexattr",
        &[source_value(&source), attribute_value],
    )?;
    let resolved = match &source {
        PathOrFd::Path(path) => Some(resolve_at(rt, &path.c, libc::AT_FDCWD).into_owned()),
        PathOrFd::Descriptor(..) => None,
    };
    // SAFETY: the names are terminated.
    let result = unsafe {
        match &source {
            PathOrFd::Descriptor(descriptor, _) => {
                libc::fremovexattr(*descriptor, attribute.as_ptr())
            }
            PathOrFd::Path(_) if follow => libc::removexattr(
                resolved.as_deref().expect("resolved path").as_ptr(),
                attribute.as_ptr(),
            ),
            PathOrFd::Path(_) => libc::lremovexattr(
                resolved.as_deref().expect("resolved path").as_ptr(),
                attribute.as_ptr(),
            ),
        }
    };
    status(rt, result, source_value(&source), Value::NONE)
}

fn listxattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, follow_symlinks] = bind(
        rt,
        "listxattr",
        args,
        names,
        ["path", "follow_symlinks"],
        0,
        1,
    )?;
    let value = if value.is_missing() || value.is_none() {
        string::from_str(rt, ".")?
    } else {
        value
    };
    let source = path_or_fd(rt, value, "listxattr")?;
    let follow = follow(rt, follow_symlinks)?;
    check_descriptor(rt, &source, follow, "listxattr")?;
    audit(rt, "os.listxattr", &[source_value(&source)])?;
    let resolved = match &source {
        PathOrFd::Path(path) => Some(resolve_at(rt, &path.c, libc::AT_FDCWD).into_owned()),
        PathOrFd::Descriptor(..) => None,
    };
    let mut size = 256_usize;
    let data = loop {
        let mut buffer = vec![0_u8; size];
        // SAFETY: the buffer is writable for `size` bytes; the path is terminated.
        let result = unsafe {
            match &source {
                PathOrFd::Descriptor(descriptor, _) => {
                    libc::flistxattr(*descriptor, buffer.as_mut_ptr().cast(), size)
                }
                PathOrFd::Path(_) if follow => libc::listxattr(
                    resolved.as_deref().expect("resolved path").as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    size,
                ),
                PathOrFd::Path(_) => libc::llistxattr(
                    resolved.as_deref().expect("resolved path").as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    size,
                ),
            }
        };
        if result >= 0 {
            buffer.truncate(result as usize);
            break buffer;
        }
        let error = errno();
        if error == libc::ERANGE && size < 65536 {
            size *= 2;
            continue;
        }
        return Err(os_error(rt, error, source_value(&source), Value::NONE));
    };
    let result = list::from_slice(rt, &[])?;
    let Some(items) = Gc::<list::List>::exact(result) else {
        return Err(crate::stdlib::clinic::internal(rt, "list"));
    };
    for name in data
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = decode_path(rt, name)?;
        list::append(rt, items, name)?;
    }
    Ok(result)
}

static GETAFFINITY: Signature =
    positional("sched_getaffinity", "posix.sched_getaffinity", &["pid"], 1);
static SETAFFINITY: Signature = positional(
    "sched_setaffinity",
    "posix.sched_setaffinity",
    &["pid", "mask"],
    2,
);

fn sched_getaffinity(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid] = clinic::bind(rt, &GETAFFINITY, args, names)?;
    let pid = fd(rt, pid)?;
    // SAFETY: an all-zero cpu_set_t is the empty set.
    let mut set: libc::cpu_set_t = unsafe { core::mem::zeroed() };
    // SAFETY: `set` is writable for its size.
    if unsafe { libc::sched_getaffinity(pid, size_of::<libc::cpu_set_t>(), &raw mut set) } != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    let result = objects::set::new(rt)?;
    let Some(cpus) = Gc::<objects::set::Set>::downcast(result) else {
        return Err(crate::stdlib::clinic::internal(rt, "set"));
    };
    for cpu in 0..libc::CPU_SETSIZE as usize {
        // SAFETY: `cpu` is below `CPU_SETSIZE` and `set` is an initialised cpu set.
        if unsafe { libc::CPU_ISSET(cpu, &set) } {
            let value = int::from_i64(rt, cpu as i64)?;
            objects::set::add(rt, cpus, value)?;
        }
    }
    Ok(result)
}

fn sched_setaffinity(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, mask] = clinic::bind(rt, &SETAFFINITY, args, names)?;
    let pid = fd(rt, pid)?;
    // SAFETY: an all-zero cpu_set_t is the empty set.
    let mut set: libc::cpu_set_t = unsafe { core::mem::zeroed() };
    let iterator = objects::container::iter(rt, mask)?;
    while let Some(item) = objects::container::next(rt, iterator)? {
        if !item.is_int_or_bool() && !rt.has_type_flags(item, TypeFlags::INT_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "expected an iterator of ints, but iterator yielded {}",
                    rt.type_name(item)
                ),
            ));
        }
        // `PyLong_AsLong`, then the range checks.
        let Some(cpu) = int::to_i64(item) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            ));
        };
        if cpu < 0 {
            return Err(rt.raise(Exc::ValueError, "negative CPU number"));
        }
        if cpu >= libc::CPU_SETSIZE as i64 {
            return Err(rt.raise(Exc::OverflowError, "invalid CPU number"));
        }
        // SAFETY: `cpu` was range-checked against `CPU_SETSIZE` above.
        unsafe { libc::CPU_SET(cpu as usize, &mut set) };
    }
    // SAFETY: `set` is a valid cpu set.
    let result =
        unsafe { libc::sched_setaffinity(pid, size_of::<libc::cpu_set_t>(), &raw const set) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn sched_getscheduler(rt: &mut Rt, _: Value, pid: Value) -> PyResult<Value> {
    let pid = fd(rt, pid)?;
    // SAFETY: scalar argument.
    let policy = unsafe { libc::sched_getscheduler(pid) };
    if policy < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(policy))
}

/// CPython's `convert_sched_param`: an `os.sched_param` whose priority fits a C `int`.
fn sched_parameter(rt: &mut Rt, value: Value) -> PyResult<libc::sched_param> {
    // SAFETY: native POSIX functions receive their current VmThread runtime.
    let expected = unsafe { VmThread::from_rt(rt) }
        .registered_type(&super::spawn::SCHED_PARAM)
        .expect("scheduler parameter type installed");
    if rt.type_of(value) != expected {
        return Err(rt.raise(Exc::TypeError, "must have a sched_param object"));
    }
    let priority = objects::container::getitem(rt, value, Value::int(0).expect("zero"))?;
    let priority = objects::number::index(rt, priority)?;
    let Some(priority) = int::to_i64(priority) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        ));
    };
    let Ok(priority) = libc::c_int::try_from(priority) else {
        return Err(rt.raise(Exc::OverflowError, "sched_priority out of range"));
    };
    // SAFETY: Linux sched_param consists entirely of integer C fields, so zero is valid.
    let mut parameter = unsafe { core::mem::zeroed::<libc::sched_param>() };
    parameter.sched_priority = priority;
    Ok(parameter)
}

static SETSCHEDULER: Signature = positional(
    "sched_setscheduler",
    "posix.sched_setscheduler",
    &["pid", "policy", "param"],
    3,
);

fn sched_setscheduler(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, policy, parameter] = clinic::bind(rt, &SETSCHEDULER, args, names)?;
    let pid = fd(rt, pid)?;
    let policy = fd(rt, policy)?;
    let parameter = sched_parameter(rt, parameter)?;
    // SAFETY: `parameter` is an initialised sched_param.
    let result = unsafe { libc::sched_setscheduler(pid, policy, &raw const parameter) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn sched_getparam(rt: &mut Rt, _: Value, pid: Value) -> PyResult<Value> {
    let pid = fd(rt, pid)?;
    // SAFETY: an all-zero sched_param is valid; the call fills it.
    let mut parameter = unsafe { core::mem::zeroed::<libc::sched_param>() };
    // SAFETY: `parameter` is writable.
    if unsafe { libc::sched_getparam(pid, &raw mut parameter) } != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // SAFETY: native POSIX functions receive their current VmThread runtime.
    let class = unsafe { VmThread::from_rt(rt) }
        .registered_type(&super::spawn::SCHED_PARAM)
        .expect("scheduler parameter type installed");
    let priority = int::from_i64(rt, i64::from(parameter.sched_priority))?;
    objects::structseq::new(rt, class, &[priority])
}

static SETPARAM: Signature = positional(
    "sched_setparam",
    "posix.sched_setparam",
    &["pid", "param"],
    2,
);

fn sched_setparam(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, parameter] = clinic::bind(rt, &SETPARAM, args, names)?;
    let pid = fd(rt, pid)?;
    let parameter = sched_parameter(rt, parameter)?;
    // SAFETY: `parameter` is an initialised sched_param.
    let result = unsafe { libc::sched_setparam(pid, &raw const parameter) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn sched_rr_get_interval(rt: &mut Rt, _: Value, pid: Value) -> PyResult<Value> {
    let pid = fd(rt, pid)?;
    let mut interval = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `interval` is writable.
    if unsafe { libc::sched_rr_get_interval(pid, &raw mut interval) } != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    Ok(Value::from_f64(
        interval.tv_sec as f64 + 1e-9 * interval.tv_nsec as f64,
    ))
}

fn clearenv(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    if let Some(env) = unsafe { VmThread::from_rt(rt) }.private_env() {
        dict::clear(rt, env);
        return Ok(Value::NONE);
    }
    // SAFETY: the process environment's writers run with the GIL held.
    let result = unsafe { libc::clearenv() };
    if result != 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    Ok(Value::NONE)
}

fn pidfd_open(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, flags] = bind(rt, "pidfd_open", args, names, ["pid", "flags"], 1, 2)?;
    let pid = fd(rt, pid)?;
    let flags = clinic::u32_mask(rt, flags, 0)?;
    // SAFETY: the pidfd_open system call takes scalars.
    let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) };
    if descriptor < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, descriptor)
}

fn getrandom(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [size, flags] = bind(rt, "getrandom", args, names, ["size", "flags"], 1, 2)?;
    let size = index_i64(rt, size, "C ssize_t")?;
    if size < 0 {
        return Err(os_error(rt, libc::EINVAL, Value::NONE, Value::NONE));
    }
    let flags = clinic::c_int(rt, flags, 0)?;
    let mut buffer = vec![0_u8; size as usize];
    let count = retry(rt, || {
        // SAFETY: the buffer is writable for its length.
        unsafe { libc::getrandom(buffer.as_mut_ptr().cast(), buffer.len(), flags as u32) }
    })?;
    buffer.truncate(count as usize);
    bytes::from_bytes(rt, &buffer)
}

fn unshare(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [flags] = bind(rt, "unshare", args, names, ["flags"], 1, 1)?;
    let flags = fd(rt, flags)?;
    // SAFETY: scalar argument.
    let result = unsafe { libc::unshare(flags) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn setns(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, kind] = bind(rt, "setns", args, names, ["fd", "nstype"], 1, 2)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    let kind = clinic::c_int(rt, kind, 0)?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::setns(descriptor, kind) };
    status(rt, result, Value::NONE, Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("pipe2", NativeFn::Keywords(pipe2)),
    MethodDef::method("eventfd", NativeFn::Keywords(eventfd)),
    MethodDef::method("eventfd_read", NativeFn::Keywords(eventfd_read)),
    MethodDef::method("eventfd_write", NativeFn::Keywords(eventfd_write)),
    MethodDef::method("timerfd_create", NativeFn::Keywords(timerfd_create)),
    MethodDef::method("timerfd_settime", NativeFn::Keywords(timerfd_settime)),
    MethodDef::method("timerfd_settime_ns", NativeFn::Keywords(timerfd_settime_ns)),
    MethodDef::method("timerfd_gettime", NativeFn::OneArg(timerfd_gettime)),
    MethodDef::method("timerfd_gettime_ns", NativeFn::OneArg(timerfd_gettime_ns)),
    MethodDef::method("memfd_create", NativeFn::Keywords(memfd_create)),
    MethodDef::method("splice", NativeFn::Keywords(splice)),
    MethodDef::method("copy_file_range", NativeFn::Keywords(copy_file_range)),
    MethodDef::method("fdatasync", NativeFn::Keywords(fdatasync)),
    MethodDef::method("posix_fallocate", NativeFn::Keywords(posix_fallocate)),
    MethodDef::method("posix_fadvise", NativeFn::Keywords(posix_fadvise)),
    MethodDef::method("getxattr", NativeFn::Keywords(getxattr)),
    MethodDef::method("setxattr", NativeFn::Keywords(setxattr)),
    MethodDef::method("removexattr", NativeFn::Keywords(removexattr)),
    MethodDef::method("listxattr", NativeFn::Keywords(listxattr)),
    MethodDef::method("sched_getaffinity", NativeFn::Keywords(sched_getaffinity)),
    MethodDef::method("sched_setaffinity", NativeFn::Keywords(sched_setaffinity)),
    MethodDef::method("sched_getscheduler", NativeFn::OneArg(sched_getscheduler)),
    MethodDef::method("sched_setscheduler", NativeFn::Keywords(sched_setscheduler)),
    MethodDef::method("sched_getparam", NativeFn::OneArg(sched_getparam)),
    MethodDef::method("sched_setparam", NativeFn::Keywords(sched_setparam)),
    MethodDef::method(
        "sched_rr_get_interval",
        NativeFn::OneArg(sched_rr_get_interval),
    ),
    MethodDef::method("_clearenv", NativeFn::NoArgs(clearenv)),
    MethodDef::method("pidfd_open", NativeFn::Keywords(pidfd_open)),
    MethodDef::method("getrandom", NativeFn::Keywords(getrandom)),
    MethodDef::method("unshare", NativeFn::Keywords(unshare)),
    MethodDef::method("setns", NativeFn::Keywords(setns)),
];
