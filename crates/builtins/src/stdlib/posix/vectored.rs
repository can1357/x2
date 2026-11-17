//! Positioned and vectored descriptor I/O (`pread`, `pwrite`, `readv`, `writev`, `preadv`,
//! `pwritev`, `readinto`, `sendfile`), `lockf`, `closerange`, `device_encoding` and macOS's
//! `_fcopyfile`.
//!
//! Vectored calls copy each Python buffer into owned storage around one `readv`/`writev`
//! system call, so no buffer export is held while signal handlers may run, and the system
//! call sees exactly CPython's iovec list (an empty list fails with `EINVAL`, as there).

use super::*;
use crate::stdlib::clinic::{self, Signature};
use objects::buffer::{self, BufferFlags};

/// Installs the descriptor I/O services.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

/// A positional-only signature of `posix` with `required` leading parameters.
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

/// Runs a byte-count system call, retrying `EINTR` after signal handlers (PEP 475).
fn retry(rt: &mut Rt, mut call: impl FnMut() -> isize) -> PyResult<usize> {
    loop {
        let count = call();
        if count >= 0 {
            return Ok(count as usize);
        }
        let error = errno();
        if error != libc::EINTR {
            return Err(os_error(rt, error, Value::NONE, Value::NONE));
        }
        // SAFETY: native calls run on their VmThread's runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
    }
}

/// An `off_t` argument (a C `long` on both platforms).
fn offset_arg(rt: &mut Rt, value: Value) -> PyResult<libc::off_t> {
    Ok(index_i64(rt, value, "C long")? as libc::off_t)
}

/// A `Py_ssize_t` length argument.
fn length_arg(rt: &mut Rt, value: Value) -> PyResult<isize> {
    Ok(index_i64(rt, value, "C ssize_t")? as isize)
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

static PREAD: Signature = positional("pread", "posix.pread", &["fd", "length", "offset"], 3);

fn pread(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, length, offset] = clinic::bind(rt, &PREAD, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let length = length_arg(rt, length)?;
    let offset = offset_arg(rt, offset)?;
    if length < 0 {
        return Err(os_error(rt, libc::EINVAL, Value::NONE, Value::NONE));
    }
    let mut data = vec![0_u8; length as usize];
    let count = retry(rt, || {
        // SAFETY: `data` is writable for its length.
        unsafe { libc::pread(descriptor, data.as_mut_ptr().cast(), data.len(), offset) }
    })?;
    data.truncate(count);
    bytes::from_bytes(rt, &data)
}

static PWRITE: Signature = positional("pwrite", "posix.pwrite", &["fd", "buffer", "offset"], 3);

fn pwrite(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, data, offset] = clinic::bind(rt, &PWRITE, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let data = contiguous_bytes(rt, data)?;
    let offset = offset_arg(rt, offset)?;
    let count = retry(rt, || {
        // SAFETY: `data` is readable for its length.
        unsafe { libc::pwrite(descriptor, data.as_ptr().cast(), data.len(), offset) }
    })?;
    int::from_i64(rt, count as i64)
}

/// The bytes of a C-contiguous bytes-like object (`y*`).
fn contiguous_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffer::get(rt, value, BufferFlags::C_CONTIGUOUS)?.to_vec()
}

/// The buffers of a vectored call: `function() arg 2 must be a sequence` otherwise.
fn sequence(rt: &mut Rt, value: Value, function: &str) -> PyResult<Vec<Value>> {
    let ty = rt.type_of(value);
    if ty.slot(objects::Slot::GetItem).is_none()
        || rt.has_type_flags(value, TypeFlags::DICT_SUBCLASS)
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function} arg 2 must be a sequence"),
        ));
    }
    let count = objects::container::len(rt, value)?;
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        items.push(objects::container::getitem(rt, value, small(index as i64))?);
    }
    Ok(items)
}

/// Owned copies of writable buffers, sized like them (their exports are checked here).
fn writable_sizes(rt: &mut Rt, buffers: &[Value]) -> PyResult<Vec<Vec<u8>>> {
    let mut storage = Vec::with_capacity(buffers.len());
    for &value in buffers {
        let length = buffer::get(rt, value, BufferFlags::WRITABLE)?.nbytes();
        storage.push(vec![0_u8; length]);
    }
    Ok(storage)
}

/// Copies `count` bytes read into `storage` back into the Python buffers, in order.
fn scatter(rt: &mut Rt, buffers: &[Value], storage: &[Vec<u8>], mut count: usize) -> PyResult<()> {
    for (&value, data) in buffers.iter().zip(storage) {
        if count == 0 {
            break;
        }
        let length = count.min(data.len());
        let mut view = buffer::get(rt, value, BufferFlags::WRITABLE)?;
        if let Some(target) = view.as_mut_slice() {
            let length = length.min(target.len());
            target[..length].copy_from_slice(&data[..length]);
        }
        count -= length;
    }
    Ok(())
}

fn iovecs_mut(storage: &mut [Vec<u8>]) -> Vec<libc::iovec> {
    storage
        .iter_mut()
        .map(|data| libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        })
        .collect()
}

fn iovecs(storage: &[Vec<u8>]) -> Vec<libc::iovec> {
    storage
        .iter()
        .map(|data| libc::iovec {
            iov_base: data.as_ptr().cast_mut().cast(),
            iov_len: data.len(),
        })
        .collect()
}

/// Owned copies of readable buffers (`a bytes-like object is required` otherwise).
fn readable(rt: &mut Rt, buffers: &[Value]) -> PyResult<Vec<Vec<u8>>> {
    buffers
        .iter()
        .map(|&value| contiguous_bytes(rt, value))
        .collect()
}

static READV: Signature = positional("readv", "posix.readv", &["fd", "buffers"], 2);

fn readv(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers] = clinic::bind(rt, &READV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let buffers = sequence(rt, buffers, "readv()")?;
    let mut storage = writable_sizes(rt, &buffers)?;
    let vectors = iovecs_mut(&mut storage);
    let count = retry(rt, || {
        // SAFETY: each iovec points at owned writable storage of its length.
        unsafe { libc::readv(descriptor, vectors.as_ptr(), vectors.len() as libc::c_int) }
    })?;
    scatter(rt, &buffers, &storage, count)?;
    int::from_i64(rt, count as i64)
}

static WRITEV: Signature = positional("writev", "posix.writev", &["fd", "buffers"], 2);

fn writev(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers] = clinic::bind(rt, &WRITEV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let buffers = sequence(rt, buffers, "writev()")?;
    let storage = readable(rt, &buffers)?;
    let vectors = iovecs(&storage);
    let count = retry(rt, || {
        // SAFETY: each iovec points at owned readable storage of its length.
        unsafe { libc::writev(descriptor, vectors.as_ptr(), vectors.len() as libc::c_int) }
    })?;
    int::from_i64(rt, count as i64)
}

static PREADV: Signature = positional(
    "preadv",
    "posix.preadv",
    &["fd", "buffers", "offset", "flags"],
    3,
);
static PWRITEV: Signature = positional(
    "pwritev",
    "posix.pwritev",
    &["fd", "buffers", "offset", "flags"],
    3,
);

/// `flags` of `preadv`/`pwritev`: nonzero needs `preadv2`/`pwritev2` (Linux).
fn vector_flags(rt: &mut Rt, flags: Value, function: &str) -> PyResult<libc::c_int> {
    let flags = clinic::c_int(rt, flags, 0)?;
    if flags != 0 && cfg!(not(target_os = "linux")) {
        return Err(rt.raise(
            Exc::NotImplementedError,
            format!("{function}: flags unavailable on this platform"),
        ));
    }
    Ok(flags)
}

fn preadv(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers, offset, flags] = clinic::bind(rt, &PREADV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let buffers = sequence(rt, buffers, "preadv2()")?;
    let offset = offset_arg(rt, offset)?;
    let flags = vector_flags(rt, flags, "preadv2")?;
    let mut storage = writable_sizes(rt, &buffers)?;
    let vectors = iovecs_mut(&mut storage);
    let count = retry(rt, || {
        let count = vectors.len() as libc::c_int;
        // SAFETY: each iovec points at owned writable storage of its length.
        unsafe {
            #[cfg(target_os = "linux")]
            if flags != 0 {
                return libc::preadv2(descriptor, vectors.as_ptr(), count, offset, flags);
            }
            libc::preadv(descriptor, vectors.as_ptr(), count, offset)
        }
    })?;
    let _ = flags;
    scatter(rt, &buffers, &storage, count)?;
    int::from_i64(rt, count as i64)
}

fn pwritev(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers, offset, flags] = clinic::bind(rt, &PWRITEV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let buffers = sequence(rt, buffers, "pwritev()")?;
    let offset = offset_arg(rt, offset)?;
    let flags = vector_flags(rt, flags, "pwritev2")?;
    let storage = readable(rt, &buffers)?;
    let vectors = iovecs(&storage);
    let count = retry(rt, || {
        let count = vectors.len() as libc::c_int;
        // SAFETY: each iovec points at owned readable storage of its length.
        unsafe {
            #[cfg(target_os = "linux")]
            if flags != 0 {
                return libc::pwritev2(descriptor, vectors.as_ptr(), count, offset, flags);
            }
            libc::pwritev(descriptor, vectors.as_ptr(), count, offset)
        }
    })?;
    let _ = flags;
    int::from_i64(rt, count as i64)
}

static READINTO: Signature = positional("readinto", "posix.readinto", &["fd", "buffer"], 2);

fn readinto(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, target] = clinic::bind(rt, &READINTO, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    // The view's borrow of the runtime ends with this statement.
    let length = buffer::get(rt, target, BufferFlags::WRITABLE)
        .map(|view| view.nbytes())
        .ok();
    let Some(length) = length else {
        let _ = rt.take_exception();
        let message = format!(
            "readinto() argument 2 must be read-write bytes-like object, not {}",
            crate::stdlib::posixsubprocess::argument_type(rt, target)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    let mut storage = vec![vec![0_u8; length]];
    let data = storage[0].as_mut_ptr();
    let count = retry(rt, || {
        // SAFETY: the storage is writable for `length` bytes.
        unsafe { libc::read(descriptor, data.cast(), length) }
    })?;
    scatter(rt, &[target], &storage, count)?;
    int::from_i64(rt, count as i64)
}

#[cfg(target_os = "macos")]
static SENDFILE: Signature = Signature {
    name: "sendfile",
    qualified: "posix.sendfile",
    params: &[
        "out_fd", "in_fd", "offset", "count", "headers", "trailers", "flags",
    ],
    positional_only: 0,
    positional: 7,
    required: 4,
};

/// `sendfile(out_fd, in_fd, offset, count, headers=(), trailers=(), flags=0)` (macOS).
#[cfg(target_os = "macos")]
fn sendfile(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [out_fd, in_fd, offset, count, headers, trailers, flags] =
        clinic::bind(rt, &SENDFILE, args, names)?;
    let out_fd = fd(rt, out_fd)?;
    let in_fd = fd(rt, in_fd)?;
    let offset = offset_arg(rt, offset)?;
    let count = offset_arg(rt, count)?;
    let flags = clinic::c_int(rt, flags, 0)?;
    if count < 0 {
        return Err(rt.raise(Exc::ValueError, "count cannot be negative"));
    }
    let mut parts = [Vec::new(), Vec::new()];
    for (slot, (value, label)) in parts
        .iter_mut()
        .zip([(headers, "headers"), (trailers, "trailers")])
    {
        if value.is_missing() {
            continue;
        }
        let items = match sequence(rt, value, "sendfile()") {
            Ok(items) => items,
            Err(error) => {
                if !rt.pending_matches(Exc::TypeError) {
                    return Err(error);
                }
                let _ = rt.take_exception();
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("sendfile() {label} must be a sequence"),
                ));
            }
        };
        *slot = readable(rt, &items)?;
    }
    let [header_storage, trailer_storage] = &parts;
    let mut header_vectors = iovecs(header_storage);
    let mut trailer_vectors = iovecs(trailer_storage);
    let header_bytes: usize = header_storage.iter().map(Vec::len).sum();
    let mut description = libc::sf_hdtr {
        headers: header_vectors.as_mut_ptr(),
        hdr_cnt: header_vectors.len() as libc::c_int,
        trailers: trailer_vectors.as_mut_ptr(),
        trl_cnt: trailer_vectors.len() as libc::c_int,
    };
    let use_description = !header_storage.is_empty() || !trailer_storage.is_empty();
    // The kernel counts header bytes against `count`; CPython adds them up front.
    let length = count + header_bytes as libc::off_t;
    loop {
        let mut sent = length;
        // SAFETY: the description's vectors point at owned storage; `sent` is writable.
        let result = unsafe {
            libc::sendfile(
                in_fd,
                out_fd,
                offset,
                &raw mut sent,
                if use_description {
                    &raw mut description
                } else {
                    core::ptr::null_mut()
                },
                flags,
            )
        };
        if result == 0 {
            return int::from_i64(rt, sent);
        }
        let error = errno();
        if (error == libc::EAGAIN || error == libc::EINTR || error == libc::EBUSY) && sent != 0 {
            return int::from_i64(rt, sent);
        }
        if error != libc::EINTR {
            return Err(os_error(rt, error, Value::NONE, Value::NONE));
        }
        // SAFETY: native calls run on their VmThread's runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
    }
}

#[cfg(target_os = "linux")]
static SENDFILE: Signature = Signature {
    name: "sendfile",
    qualified: "posix.sendfile",
    params: &["out_fd", "in_fd", "offset", "count"],
    positional_only: 0,
    positional: 4,
    required: 4,
};

/// `sendfile(out_fd, in_fd, offset, count)` (Linux; `offset=None` uses the file position).
#[cfg(target_os = "linux")]
fn sendfile(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [out_fd, in_fd, offset, count] = clinic::bind(rt, &SENDFILE, args, names)?;
    let out_fd = fd(rt, out_fd)?;
    let in_fd = fd(rt, in_fd)?;
    let mut position = if offset.is_none() {
        None
    } else {
        Some(offset_arg(rt, offset)?)
    };
    let count = length_arg(rt, count)?;
    // Argument Clinic's `Py_ssize_t(allow_negative=False)` (CPython 3.15).
    if count < 0 {
        return Err(rt.raise(Exc::ValueError, "count cannot be negative"));
    }
    let count = count as usize;
    let sent = retry(rt, || {
        let pointer = position
            .as_mut()
            .map_or(core::ptr::null_mut(), core::ptr::from_mut);
        // SAFETY: the offset pointer is null or a live off_t.
        unsafe { libc::sendfile(out_fd, in_fd, pointer, count) }
    })?;
    int::from_i64(rt, sent as i64)
}

static LOCKF: Signature = positional("lockf", "posix.lockf", &["fd", "command", "length"], 3);

fn lockf(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, command, length] = clinic::bind(rt, &LOCKF, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let command = fd(rt, command)?;
    let length = offset_arg(rt, length)?;
    let audit_length = int::from_i64(rt, length)?;
    audit(
        rt,
        "os.lockf",
        &[
            small(i64::from(descriptor)),
            small(i64::from(command)),
            audit_length,
        ],
    )?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::lockf(descriptor, command, length) };
    status(rt, result, Value::NONE, Value::NONE)
}

static CLOSERANGE: Signature =
    positional("closerange", "posix.closerange", &["fd_low", "fd_high"], 2);

fn closerange(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [low, high] = clinic::bind(rt, &CLOSERANGE, args, names)?;
    let low = fd(rt, low)?.max(0);
    let high = fd(rt, high)?;
    // SAFETY: sysconf only reads a configuration value.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let limit = if limit < 0 {
        256
    } else {
        limit.min(libc::c_long::from(libc::c_int::MAX)) as libc::c_int
    };
    for descriptor in low..high.min(limit) {
        // SAFETY: closing a descriptor number; errors are ignored, as in CPython.
        unsafe { libc::close(descriptor) };
    }
    Ok(Value::NONE)
}

fn device_encoding(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor] = bind(rt, "device_encoding", args, names, ["fd"], 1, 1)?;
    let descriptor = fd(rt, descriptor)?;
    if !super::fd::isatty(descriptor) {
        return Ok(Value::NONE);
    }
    // The interpreter's locale encoding is UTF-8 (x2 runs in a UTF-8 locale).
    string::from_str(rt, "UTF-8")
}

#[cfg(target_os = "macos")]
static FCOPYFILE: Signature = positional(
    "_fcopyfile",
    "posix._fcopyfile",
    &["in_fd", "out_fd", "flags"],
    3,
);

/// `_fcopyfile(in_fd, out_fd, flags)`: macOS `fcopyfile(3)` for `shutil`.
#[cfg(target_os = "macos")]
fn fcopyfile(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, output, flags] = clinic::bind(rt, &FCOPYFILE, args, names)?;
    let input = fd(rt, input)?;
    let output = fd(rt, output)?;
    let flags = fd(rt, flags)?;
    // SAFETY: descriptors and flags are scalars; a null state is allowed.
    let result = unsafe {
        libc::fcopyfile(
            input,
            output,
            core::ptr::null_mut(),
            flags as libc::copyfile_flags_t,
        )
    };
    status(rt, result, Value::NONE, Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("pread", NativeFn::Keywords(pread)),
    MethodDef::method("pwrite", NativeFn::Keywords(pwrite)),
    MethodDef::method("readv", NativeFn::Keywords(readv)),
    MethodDef::method("writev", NativeFn::Keywords(writev)),
    MethodDef::method("preadv", NativeFn::Keywords(preadv)),
    MethodDef::method("pwritev", NativeFn::Keywords(pwritev)),
    MethodDef::method("readinto", NativeFn::Keywords(readinto)),
    MethodDef::method("sendfile", NativeFn::Keywords(sendfile)),
    MethodDef::method("lockf", NativeFn::Keywords(lockf)),
    MethodDef::method("closerange", NativeFn::Keywords(closerange)),
    MethodDef::method("device_encoding", NativeFn::Keywords(device_encoding)),
    #[cfg(target_os = "macos")]
    MethodDef::method("_fcopyfile", NativeFn::Keywords(fcopyfile)),
];
