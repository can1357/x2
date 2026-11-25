//! Positioned and vectored descriptor I/O (`pread`, `pwrite`, `readv`, `writev`, `preadv`,
//! `pwritev`, `readinto`, `sendfile`), `lockf`, `closerange`, `device_encoding` and macOS's
//! `_fcopyfile`.
//!
//! The system calls run with the GIL released, as in CPython. Python buffers stay pinned
//! (`objects::buffer::PinnedView`) for the duration of the call, and the system call sees
//! exactly CPython's iovec list (an empty list fails with `EINVAL`, as there).

use super::*;
use crate::stdlib::clinic::{self, Signature};
use crate::stdlib::release;
use objects::buffer::{self, BufferFlags, PinnedView};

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

/// Runs a byte-count system call with the GIL released, retrying `EINTR` after signal
/// handlers (PEP 475); `Ok(Err(errno))` reports the failure.
fn retry(
    rt: &mut Rt,
    mut call: impl FnMut() -> isize + Send,
) -> PyResult<Result<usize, libc::c_int>> {
    release::syscall(rt, || release::check_size(call()))
}

/// The byte count of a [`retry`], raising `OSError` for its failure.
fn counted(rt: &mut Rt, result: PyResult<Result<usize, libc::c_int>>) -> PyResult<usize> {
    result?.map_err(|error| os_error(rt, error, Value::NONE, Value::NONE))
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

/// The pinned C-contiguous export of a bytes-like object (`y*`, or `w*` with `WRITABLE`).
fn pin(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<PinnedView> {
    buffer::get(rt, value, flags).map(buffer::BufferView::detach)
}

/// The pinned exports of a vectored call's buffers (CPython's `iov_setup`); on failure the
/// ones already pinned are released.
fn pin_all(rt: &mut Rt, buffers: &[Value], flags: BufferFlags) -> PyResult<Vec<PinnedView>> {
    let mut pins = Vec::with_capacity(buffers.len());
    for &value in buffers {
        match pin(rt, value, flags) {
            Ok(pinned) => pins.push(pinned),
            Err(error) => {
                release_all(rt, pins);
                return Err(error);
            }
        }
    }
    Ok(pins)
}

/// Ends the pins of [`pin_all`], with the GIL held.
fn release_all(rt: &mut Rt, pins: Vec<PinnedView>) {
    for pinned in pins {
        pinned.release(rt);
    }
}

/// The iovecs of exports pinned writable (`readv`, `preadv`), for the call's closure.
fn iovecs_mut(pins: &[PinnedView]) -> release::Detached<Vec<libc::iovec>> {
    let vectors: Vec<libc::iovec> = pins
        .iter()
        .map(|pinned| {
            // `Some`: the export was taken writable and C-contiguous.
            let mut raw = pinned.as_raw_mut().expect("writable C-contiguous export");
            // SAFETY: the export stays pinned until the call's pins are released, after the
            // vectors are last used; the slice ends here, only its address is kept.
            let data = unsafe { raw.as_mut_slice() };
            libc::iovec {
                iov_base: data.as_mut_ptr().cast(),
                iov_len: data.len(),
            }
        })
        .collect();
    // SAFETY: the vectors hold no heap reference and address pinned exports that only the
    // calling thread uses until their pins are released.
    unsafe { release::Detached::new(vectors) }
}

/// The iovecs of pinned C-contiguous exports (`writev`, `pwritev`, `sendfile`).
fn iovecs(pins: &[PinnedView]) -> release::Detached<Vec<libc::iovec>> {
    let vectors: Vec<libc::iovec> = pins
        .iter()
        .map(|pinned| {
            // `Some`: the export was taken C-contiguous.
            let raw = pinned.as_raw().expect("C-contiguous export");
            // SAFETY: the export stays pinned until the call's pins are released, after the
            // vectors are last used.
            let data = unsafe { raw.as_slice() };
            libc::iovec {
                iov_base: data.as_ptr().cast_mut().cast(),
                iov_len: data.len(),
            }
        })
        .collect();
    // SAFETY: as in `iovecs_mut`.
    unsafe { release::Detached::new(vectors) }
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
    let result = retry(rt, || {
        // SAFETY: `data` is writable for its length.
        unsafe { libc::pread(descriptor, data.as_mut_ptr().cast(), data.len(), offset) }
    });
    let count = counted(rt, result)?;
    data.truncate(count);
    bytes::from_bytes(rt, &data)
}

static PWRITE: Signature = positional("pwrite", "posix.pwrite", &["fd", "buffer", "offset"], 3);

fn pwrite(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, data, offset] = clinic::bind(rt, &PWRITE, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let data = pin(rt, data, BufferFlags::C_CONTIGUOUS)?;
    let offset = match offset_arg(rt, offset) {
        Ok(offset) => offset,
        Err(error) => {
            data.release(rt);
            return Err(error);
        }
    };
    // `Some`: the export was taken C-contiguous.
    let raw = data.as_raw().expect("C-contiguous export");
    // SAFETY: the export stays pinned until it is released below, after the call.
    let input = unsafe { raw.as_slice() };
    let result = retry(rt, || {
        // SAFETY: `input` is readable for its length.
        unsafe { libc::pwrite(descriptor, input.as_ptr().cast(), input.len(), offset) }
    });
    data.release(rt);
    let count = counted(rt, result)?;
    int::from_i64(rt, count as i64)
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

static READV: Signature = positional("readv", "posix.readv", &["fd", "buffers"], 2);

fn readv(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers] = clinic::bind(rt, &READV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let buffers = sequence(rt, buffers, "readv()")?;
    let pins = pin_all(rt, &buffers, BufferFlags::WRITABLE)?;
    let mut vectors = iovecs_mut(&pins);
    let result = retry(rt, || {
        let vectors = vectors.get_mut();
        // SAFETY: each iovec addresses a pinned writable export of its length.
        unsafe { libc::readv(descriptor, vectors.as_ptr(), vectors.len() as libc::c_int) }
    });
    release_all(rt, pins);
    let count = counted(rt, result)?;
    int::from_i64(rt, count as i64)
}

static WRITEV: Signature = positional("writev", "posix.writev", &["fd", "buffers"], 2);

fn writev(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers] = clinic::bind(rt, &WRITEV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    // Framed writes commonly consist of a header and payload. With two native
    // spans the tuple already holds the arguments: neither dynamic subscription,
    // three scratch Vecs nor heap-allocated detached buffer guards are needed.
    if let Some(pair) = Gc::<objects::tuple::Tuple>::exact(buffers)
        && let &[a, b] = objects::tuple::as_slice(&pair)
        && [a, b].into_iter().all(|v| rt.is_exact(v, BuiltinType::Bytes) || rt.is_exact(v, BuiltinType::MemoryView))
    {
        return buffer::with_raw_export(rt, a, |rt, first| {
            buffer::with_raw_export(rt, b, |rt, second| {
                let result = retry(rt, move || {
                    let vectors = [first, second].map(|span| libc::iovec {
                        iov_base: span.as_ptr().cast_mut().cast(),
                        iov_len: span.nbytes(),
                    });
                    // SAFETY: both export scopes remain live across the system call and retries.
                    unsafe { libc::writev(descriptor, vectors.as_ptr(), 2) }
                });
                let count = counted(rt, result)?;
                int::from_i64(rt, count as i64)
            })
        });
    }
    let buffers = sequence(rt, buffers, "writev()")?;
    let pins = pin_all(rt, &buffers, BufferFlags::C_CONTIGUOUS)?;
    let mut vectors = iovecs(&pins);
    let result = retry(rt, || {
        let vectors = vectors.get_mut();
        // SAFETY: each iovec addresses a pinned readable export of its length.
        unsafe { libc::writev(descriptor, vectors.as_ptr(), vectors.len() as libc::c_int) }
    });
    release_all(rt, pins);
    let count = counted(rt, result)?;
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
    let pins = pin_all(rt, &buffers, BufferFlags::WRITABLE)?;
    let mut vectors = iovecs_mut(&pins);
    let result = retry(rt, || {
        let vectors = vectors.get_mut();
        let count = vectors.len() as libc::c_int;
        // SAFETY: each iovec addresses a pinned writable export of its length.
        unsafe {
            #[cfg(target_os = "linux")]
            if flags != 0 {
                return libc::preadv2(descriptor, vectors.as_ptr(), count, offset, flags);
            }
            libc::preadv(descriptor, vectors.as_ptr(), count, offset)
        }
    });
    let _ = flags;
    release_all(rt, pins);
    let count = counted(rt, result)?;
    int::from_i64(rt, count as i64)
}

fn pwritev(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, buffers, offset, flags] = clinic::bind(rt, &PWRITEV, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let buffers = sequence(rt, buffers, "pwritev()")?;
    let offset = offset_arg(rt, offset)?;
    let flags = vector_flags(rt, flags, "pwritev2")?;
    let pins = pin_all(rt, &buffers, BufferFlags::C_CONTIGUOUS)?;
    let mut vectors = iovecs(&pins);
    let result = retry(rt, || {
        let vectors = vectors.get_mut();
        let count = vectors.len() as libc::c_int;
        // SAFETY: each iovec addresses a pinned readable export of its length.
        unsafe {
            #[cfg(target_os = "linux")]
            if flags != 0 {
                return libc::pwritev2(descriptor, vectors.as_ptr(), count, offset, flags);
            }
            libc::pwritev(descriptor, vectors.as_ptr(), count, offset)
        }
    });
    let _ = flags;
    release_all(rt, pins);
    let count = counted(rt, result)?;
    int::from_i64(rt, count as i64)
}

static READINTO: Signature = positional("readinto", "posix.readinto", &["fd", "buffer"], 2);

fn readinto(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, target] = clinic::bind(rt, &READINTO, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let Ok(pinned) = pin(rt, target, BufferFlags::WRITABLE) else {
        let _ = rt.take_exception();
        let message = format!(
            "readinto() argument 2 must be read-write bytes-like object, not {}",
            crate::stdlib::clinic::argument_type(rt, target)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    // `Some`: the export was taken writable and C-contiguous.
    let mut raw = pinned.as_raw_mut().expect("writable C-contiguous export");
    // SAFETY: the export stays pinned until it is released below, after the read; this is
    // its only slice.
    let output = unsafe { raw.as_mut_slice() };
    // `_Py_read`: the GIL is released and `EINTR` retried after signal handlers.
    let result = super::fd::read(rt, descriptor, output);
    pinned.release(rt);
    let count = counted(rt, result)?;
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

/// The pinned buffers of `sendfile`'s `headers` or `trailers` sequence (macOS).
#[cfg(target_os = "macos")]
fn sendfile_part(rt: &mut Rt, value: Value, label: &str) -> PyResult<Vec<PinnedView>> {
    if value.is_missing() {
        return Ok(Vec::new());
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
    pin_all(rt, &items, BufferFlags::C_CONTIGUOUS)
}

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
    let header_pins = sendfile_part(rt, headers, "headers")?;
    let trailer_pins = match sendfile_part(rt, trailers, "trailers") {
        Ok(pins) => pins,
        Err(error) => {
            release_all(rt, header_pins);
            return Err(error);
        }
    };
    let mut header_vectors = iovecs(&header_pins).into_inner();
    let mut trailer_vectors = iovecs(&trailer_pins).into_inner();
    let header_bytes: usize = header_pins.iter().map(PinnedView::nbytes).sum();
    let description = libc::sf_hdtr {
        headers: header_vectors.as_mut_ptr(),
        hdr_cnt: header_vectors.len() as libc::c_int,
        trailers: trailer_vectors.as_mut_ptr(),
        trl_cnt: trailer_vectors.len() as libc::c_int,
    };
    // SAFETY: the description addresses the vectors above, which live until the function
    // returns and address pinned exports that only this thread uses until released.
    let mut description = unsafe { release::Detached::new(description) };
    let use_description = !header_pins.is_empty() || !trailer_pins.is_empty();
    // The kernel counts header bytes against `count`; CPython adds them up front.
    let length = count + header_bytes as libc::off_t;
    let outcome = loop {
        let (result, sent) = release::released(rt, || {
            let description = description.get_mut();
            let mut sent = length;
            // SAFETY: the description's vectors address pinned exports; `sent` is writable.
            let result = unsafe {
                libc::sendfile(
                    in_fd,
                    out_fd,
                    offset,
                    &raw mut sent,
                    if use_description {
                        core::ptr::from_mut(description)
                    } else {
                        core::ptr::null_mut()
                    },
                    flags,
                )
            };
            (release::check(result), sent)
        });
        match result {
            Ok(_) => break Ok(Ok(sent)),
            Err(error)
                if (error == libc::EAGAIN || error == libc::EINTR || error == libc::EBUSY)
                    && sent != 0 =>
            {
                break Ok(Ok(sent));
            }
            Err(libc::EINTR) => {
                // PEP 475: run signal handlers (which may raise) before retrying.
                // SAFETY: native calls run on their VmThread's runtime.
                if let Err(raised) = unsafe { VmThread::from_rt(rt) }.service_poll() {
                    break Err(raised);
                }
            }
            Err(error) => break Ok(Err(error)),
        }
    };
    release_all(rt, header_pins);
    release_all(rt, trailer_pins);
    match outcome? {
        Ok(sent) => int::from_i64(rt, sent),
        Err(error) => Err(os_error(rt, error, Value::NONE, Value::NONE)),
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
    let result = retry(rt, || {
        let pointer = position
            .as_mut()
            .map_or(core::ptr::null_mut(), core::ptr::from_mut);
        // SAFETY: the offset pointer is null or a live off_t.
        unsafe { libc::sendfile(out_fd, in_fd, pointer, count) }
    });
    let sent = counted(rt, result)?;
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
    // CPython releases the GIL (`F_LOCK` may wait for another process or thread) and does
    // not retry `EINTR`; its `OSError` runs the signal handlers first, which also raises a
    // pending `_x2.interrupt` (ADR 0209).
    let result = release::interruptible(rt, || {
        // SAFETY: scalar arguments.
        release::check(unsafe { libc::lockf(descriptor, command, length) })
    });
    if result == Err(libc::EINTR) {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
    }
    super::descriptors::released_status(rt, result, Value::NONE, Value::NONE)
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
    // CPython closes the range with the GIL released.
    release::released(rt, || {
        for descriptor in low..high.min(limit) {
            // SAFETY: closing a descriptor number; errors are ignored, as in CPython.
            unsafe { libc::close(descriptor) };
        }
    });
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

/// `_fcopyfile(in_fd, out_fd, flags)`: macOS `fcopyfile(3)` for `shutil`, with the GIL
/// released as in CPython.
#[cfg(target_os = "macos")]
fn fcopyfile(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, output, flags] = clinic::bind(rt, &FCOPYFILE, args, names)?;
    let input = fd(rt, input)?;
    let output = fd(rt, output)?;
    let flags = fd(rt, flags)?;
    let result = release::released(rt, || {
        // SAFETY: descriptors and flags are scalars; a null state is allowed.
        release::check(unsafe {
            libc::fcopyfile(
                input,
                output,
                core::ptr::null_mut(),
                flags as libc::copyfile_flags_t,
            )
        })
    });
    super::descriptors::released_status(rt, result, Value::NONE, Value::NONE)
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
