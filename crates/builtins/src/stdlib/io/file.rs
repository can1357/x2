//! Unbuffered native descriptor streams.

use super::*;
use crate::stdlib::posix::fd;
use core::cell::Cell;
use objects::{TypeFlags, buffer, bytes, dict, native, repr, typeops};

/// Registry identity of `_io.FileIO`.
pub static FILE_IO: TypeKey = TypeKey::new("_io.FileIO");

struct File {
    descriptor: Cell<i32>,
    closefd: Cell<bool>,
    readable: Cell<bool>,
    writable: Cell<bool>,
    appending: Cell<bool>,
    created: Cell<bool>,
    /// Opened with `w`: the mode reads back as `wb+` rather than `rb+` when also readable.
    truncating: Cell<bool>,
    seekable: Cell<Option<bool>>,
    block_size: Cell<usize>,
    initial_size: Cell<i64>,
    /// The descriptor was not a character device when opened (CPython's `stat_atopen`, which
    /// truncation discards): `_isatty_open_only()` is false without an `ioctl`.
    known_not_terminal: Cell<bool>,
    finalizing: Cell<bool>,
    standard_stream: Cell<bool>,
}

impl File {
    const fn new() -> Self {
        Self {
            descriptor: Cell::new(-1),
            closefd: Cell::new(true),
            readable: Cell::new(false),
            writable: Cell::new(false),
            appending: Cell::new(false),
            created: Cell::new(false),
            truncating: Cell::new(false),
            seekable: Cell::new(None),
            block_size: Cell::new(DEFAULT_BUFFER_SIZE),
            initial_size: Cell::new(0),
            known_not_terminal: Cell::new(false),
            finalizing: Cell::new(false),
            standard_stream: Cell::new(false),
        }
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let descriptor = self.descriptor.replace(-1);
        if descriptor >= 0 && self.closefd.get() {
            let _ = fd::close_raw(descriptor);
        }
    }
}

// SAFETY: File contains no GC edges; Drop closes only its own descriptor, without Python.
unsafe impl native::NativeObject for File {}

/// Registers `FileIO` without opening any descriptors.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&FILE_IO).is_some() {
        return Ok(());
    }
    let base = vm
        .registered_type(&RAW_IO_BASE)
        .expect("raw I/O base installed");
    let class = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "FileIO",
            module: "_io",
            doc: Some("Open a file. The mode can be 'r', 'w', 'x' or 'a', optionally with '+'."),
            layout: layout(),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[base],
    )?;
    vm.register_type(&FILE_IO, class);
    Ok(())
}

/// Marks a canonical process stream without affecting user-created fd wrappers.
pub(super) fn mark_standard(this: Value) -> bool {
    if let Some(file) = native::get::<File>(&this) {
        file.standard_stream.set(true);
        true
    } else {
        false
    }
}

/// Reports native ownership edges for shutdown protection without Python callbacks.
pub(super) fn shutdown_children(this: Value) -> Option<[Value; 2]> {
    native::get::<File>(&this).map(|_| [Value::NONE; 2])
}

/// Identifies canonical process streams, which survive queue-driven finalization.
pub(super) fn is_standard(this: Value) -> bool {
    native::get::<File>(&this).is_some_and(|file| file.standard_stream.get())
}

/// Sets `FileIO`'s finalizing flag before its warning and close protocol.
pub(super) fn prepare_finalizer(this: Value) -> bool {
    if let Some(file) = native::get::<File>(&this) {
        if !file.standard_stream.get() {
            file.finalizing.set(true);
        }
        true
    } else {
        false
    }
}

fn state(this: &Value) -> &File {
    native::get::<File>(this).expect("FileIO receiver")
}

fn descriptor(rt: &mut Rt, this: Value) -> PyResult<i32> {
    let descriptor = state(&this).descriptor.get();
    if descriptor < 0 {
        Err(rt.raise(Exc::ValueError, "I/O operation on closed file"))
    } else {
        Ok(descriptor)
    }
}

fn readable_descriptor(rt: &mut Rt, this: Value) -> PyResult<i32> {
    let descriptor = descriptor(rt, this)?;
    if !state(&this).readable.get() {
        return Err(unsupported(rt, "File not open for reading"));
    }
    Ok(descriptor)
}

/// [`exact_readinto_uninit`] into bytes that are already initialized (a caller's exported
/// target buffer).
pub(super) fn exact_readinto(
    rt: &mut Rt,
    raw: Value,
    data: &mut [u8],
) -> Option<PyResult<Option<usize>>> {
    // SAFETY: MaybeUninit<u8> has u8's layout; the bytes are initialized already and the read
    // only writes initialized bytes into this exclusive span.
    let data = unsafe {
        core::slice::from_raw_parts_mut(
            data.as_mut_ptr().cast::<core::mem::MaybeUninit<u8>>(),
            data.len(),
        )
    };
    exact_readinto_uninit(rt, raw, data)
}

/// `FileIO.readinto` straight into the buffered layer's storage. Only the reported
/// prefix is initialized; `Ok(None)` means would-block and outer `None` declines a subclass.
pub(super) fn exact_readinto_uninit(
    rt: &mut Rt,
    raw: Value,
    data: &mut [core::mem::MaybeUninit<u8>],
) -> Option<PyResult<Option<usize>>> {
    // SAFETY: built-in I/O runs on the runtime embedded in a live VmThread.
    if !unsafe { VmThread::from_rt(rt) }.is_registered_exact(raw, &FILE_IO) {
        return None;
    }
    let descriptor = match readable_descriptor(rt, raw) {
        Ok(descriptor) => descriptor,
        Err(error) => return Some(Err(error)),
    };
    Some(match fd::read_uninit(rt, descriptor, data) {
        Ok(Ok(count)) => Ok(Some(count)),
        Ok(Err(errno)) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => Ok(None),
        Ok(Err(errno)) => Err(fd::raise_errno(rt, errno, Value::NONE)),
        Err(error) => Err(error),
    })
}

/// `raw.write(data)` of an exact `FileIO` whose instance dictionary (`open` stores `name`
/// there) does not shadow `write`, for a caller that discards the method's result (so a
/// short count or would-block `None` is success). Outer `None` declines any other writer.
pub(super) fn exact_raw_write(rt: &mut Rt, raw: Value, data: &[u8]) -> Option<PyResult<()>> {
    // SAFETY: built-in I/O runs on the runtime embedded in a live VmThread.
    if !unsafe { VmThread::from_rt(rt) }.is_registered_exact(raw, &FILE_IO) {
        return None;
    }
    if let Some(attributes) = objects::attrs::existing_dict(rt, raw) {
        let key = match intern::intern_static(rt, "write") {
            Ok(key) => key,
            Err(error) => return Some(Err(error)),
        };
        if dict::lookup_fast(rt, attributes, key) != Some(None) {
            return None;
        }
    }
    let descriptor = match writable_descriptor(rt, raw) {
        Ok(descriptor) => descriptor,
        Err(error) => return Some(Err(error)),
    };
    Some(match fd::write(rt, descriptor, data) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(errno)) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => Ok(()),
        Ok(Err(errno)) => Err(fd::raise_errno(rt, errno, Value::NONE)),
        Err(error) => Err(error),
    })
}

/// The open, writable descriptor of an exact `FileIO` whose instance dictionary does not
/// shadow `write`, for a caller that writes to it directly (the JavaScript console, through
/// [`super::text::write_direct`]); `None` for any other raw stream.
#[cfg(unix)]
pub(super) fn direct_descriptor(rt: &mut Rt, raw: Value) -> Option<i32> {
    // SAFETY: built-in I/O runs on the runtime embedded in a live VmThread.
    if !unsafe { VmThread::from_rt(rt) }.is_registered_exact(raw, &FILE_IO) {
        return None;
    }
    if let Some(attributes) = objects::attrs::existing_dict(rt, raw) {
        let key = intern::intern_static(rt, "write").ok()?;
        if dict::lookup_fast(rt, attributes, key) != Some(None) {
            return None;
        }
    }
    let file = state(&raw);
    let descriptor = file.descriptor.get();
    (descriptor >= 0 && file.writable.get()).then_some(descriptor)
}

/// Whether an exact `FileIO` is closed, read from its descriptor as CPython's
/// `_PyFileIO_closed` does for a buffered stream's `fast_closed_checks`. The caller already
/// knows `raw` is an exact `FileIO` (`FileIO` is immutable: an instance's class never changes;
/// a subclass may override `closed`).
pub(super) fn known_closed(raw: Value) -> bool {
    native::get::<File>(&raw).is_none_or(|file| file.descriptor.get() < 0)
}

fn writable_descriptor(rt: &mut Rt, this: Value) -> PyResult<i32> {
    let descriptor = descriptor(rt, this)?;
    if !state(&this).writable.get() {
        return Err(unsupported(rt, "File not open for writing"));
    }
    Ok(descriptor)
}

fn new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("FileIO.__new__ class");
    native::alloc(rt, class, File::new())
}

struct Mode {
    readable: bool,
    writable: bool,
    appending: bool,
    created: bool,
    truncating: bool,
    flags: i32,
}

fn mode(rt: &mut Rt, value: Value) -> PyResult<Mode> {
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "FileIO() argument 'mode' must be str, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let mut primary = None;
    let mut plus = false;
    for cp in string::code_points(text) {
        match cp {
            98 => {}
            43 if !plus => plus = true,
            114 | 119 | 120 | 97 if primary.is_none() => primary = Some(cp),
            43 | 114 | 119 | 120 | 97 => {
                return Err(rt.raise(
                    Exc::ValueError,
                    "Must have exactly one of create/read/write/append mode and at most one plus",
                ));
            }
            _ => return Err(rt.raise(Exc::ValueError, format!("invalid mode: {}", *text))),
        }
    }
    let Some(primary) = primary else {
        return Err(rt.raise(
            Exc::ValueError,
            "Must have exactly one of create/read/write/append mode and at most one plus",
        ));
    };
    let readable = primary == 114 || plus;
    let writable = primary != 114 || plus;
    let mut flags = if readable && writable {
        libc::O_RDWR
    } else if writable {
        libc::O_WRONLY
    } else {
        libc::O_RDONLY
    };
    flags |= match primary {
        119 => libc::O_CREAT | libc::O_TRUNC,
        120 => libc::O_CREAT | libc::O_EXCL,
        97 => libc::O_CREAT | libc::O_APPEND,
        _ => 0,
    };
    Ok(Mode {
        readable,
        writable,
        appending: primary == 97,
        created: primary == 120,
        truncating: primary == 119,
        flags: flags | libc::O_CLOEXEC,
    })
}

struct InitialDescriptor {
    descriptor: i32,
    owned: bool,
}

impl Drop for InitialDescriptor {
    fn drop(&mut self) {
        if self.owned {
            let _ = fd::close_raw(self.descriptor);
        }
    }
}

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let mut roots = abi::RootRange::new(&raw const this, 1);
    // SAFETY: this and roots stay at fixed addresses until every return rejoins below.
    unsafe { rt.thread_mut().link_roots(&raw mut roots) };
    // A file `close` withdrew from finalization is open again, and so are the streams over
    // it that withdrew while it was closed.
    let reopened = marked_closed(rt, this);
    let result = initialize(rt, this, args, names);
    if reopened && result.is_ok() {
        if rt.type_of(this).has_flags(TypeFlags::HAS_FINALIZER) {
            rt.register_finalizer(this);
        }
        reregister_streams_over(rt, this);
    }
    // SAFETY: the range was linked above and initialize cannot bypass this unlink.
    unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
    result
}

fn audit_open(rt: &mut Rt, name: Value, mode: Value, flags: i32) -> PyResult<()> {
    let mode = if rt.is_exact(mode, BuiltinType::Str) {
        mode
    } else {
        let text = Gc::<string::Str>::downcast(mode).expect("validated file mode");
        string::from_str(rt, &text.to_string())?
    };
    let flags = int::from_i64(rt, i64::from(flags))?;
    // SAFETY: native FileIO methods receive their current VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, "open", &[name, mode, flags])
}

fn initialize(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let file = state(&this);
    let old = file.descriptor.replace(-1);
    if old >= 0 && file.closefd.get() {
        fd::close(rt, old)?;
    }
    mark_open(rt, this);
    file.seekable.set(None);
    let [name, mode_value, closefd, opener] = bind(
        rt,
        "FileIO",
        args,
        names,
        ["file", "mode", "closefd", "opener"],
        1,
        4,
    )?;
    let mode_value = if mode_value.is_missing() {
        rt.shared().consts.latin1_chars[usize::from(b'r')]
    } else {
        mode_value
    };
    let mode = mode(rt, mode_value)?;
    let closefd = number::truthy(rt, default(closefd, Value::TRUE))?;
    file.closefd.set(closefd);
    file.readable.set(mode.readable);
    file.writable.set(mode.writable);
    file.appending.set(mode.appending);
    file.created.set(mode.created);
    file.truncating.set(mode.truncating);
    let is_path =
        Gc::<string::Str>::downcast(name).is_some() || Gc::<bytes::Bytes>::downcast(name).is_some();
    let indexed = !is_path && rt.type_of(name).slot(objects::Slot::Index).is_some();
    // `PyLong_AsInt(nameobj)`: a descriptor, unless the conversion overflows (then, as in
    // CPython, the value is tried as a path and the path conversion reports the error).
    let given = if name.is_int_or_bool() || indexed {
        if rt.is_exact(name, BuiltinType::Bool) {
            // SAFETY: all native I/O entry points receive a VmThread runtime.
            let vm = unsafe { VmThread::from_rt(rt) };
            let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
            vm.warn(category, "bool is used as a file descriptor", 1)?;
        }
        match fd::descriptor(rt, name) {
            Ok(descriptor) => Some(descriptor),
            Err(raised) => {
                if !rt.catch(Exc::OverflowError) {
                    return Err(raised);
                }
                None
            }
        }
    } else {
        None
    };
    let mut descriptor = if let Some(descriptor) = given {
        if descriptor < 0 {
            return Err(rt.raise(Exc::ValueError, "negative file descriptor"));
        }
        audit_open(rt, name, mode_value, mode.flags)?;
        InitialDescriptor {
            descriptor,
            owned: false,
        }
    } else {
        let pathname = fd::path_value(rt, name)?;
        // `PyUnicode_FSConverter` rejects NUL before the `closefd` check.
        let has_nul = if let Some(text) = Gc::<string::Str>::downcast(pathname) {
            string::code_points(text).any(|point| point == 0)
        } else {
            Gc::<bytes::Bytes>::downcast(pathname)
                .is_some_and(|data| bytes::as_bytes(&data).contains(&0))
        };
        if has_nul {
            return Err(rt.raise(Exc::ValueError, "embedded null byte"));
        }
        if !closefd {
            return Err(rt.raise(Exc::ValueError, "Cannot use closefd=False with file name"));
        }
        audit_open(rt, name, mode_value, mode.flags)?;
        let default_open = opener.is_missing() || opener.is_none();
        let descriptor = if default_open {
            fd::open(rt, pathname, mode.flags, 0o666)?
        } else {
            let flags = int::from_i64(rt, i64::from(mode.flags))?;
            let value = call::call(rt, opener, &[name, flags], Value::NONE)?;
            if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
                return Err(rt.raise(Exc::TypeError, "expected integer from opener"));
            }
            let descriptor = fd::descriptor(rt, value)?;
            if descriptor < 0 {
                return Err(rt.raise(Exc::ValueError, format!("opener returned {descriptor}")));
            }
            descriptor
        };
        let descriptor = InitialDescriptor {
            descriptor,
            owned: true,
        };
        // `fd::open` opens with `O_CLOEXEC`; an opener's descriptor is made non-inheritable
        // here, as CPython's `_Py_set_inheritable` does.
        if !default_open {
            fd::set_cloexec(rt, descriptor.descriptor)?;
        }
        descriptor
    };
    let metadata = fd::metadata(rt, descriptor.descriptor)?;
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`mode_t` is `u16` on macOS")
    )]
    let st_mode = u32::from(metadata.st_mode);
    if st_mode & 0o170000 == 0o040000 {
        return Err(fd::raise_errno(rt, libc::EISDIR, name));
    }
    file.block_size.set(if metadata.st_blksize > 0 {
        metadata.st_blksize as usize
    } else {
        DEFAULT_BUFFER_SIZE
    });
    file.initial_size.set(metadata.st_size);
    file.known_not_terminal.set(st_mode & 0o170000 != 0o020000);
    if mode.appending {
        match fd::seek_raw(descriptor.descriptor, 0, libc::SEEK_END) {
            Ok(_) => file.seekable.set(Some(true)),
            Err(libc::ESPIPE) => file.seekable.set(Some(false)),
            Err(errno) => return Err(fd::raise_errno(rt, errno, Value::NONE)),
        }
    }
    setattr(rt, this, "name", name)?;
    file.descriptor.set(descriptor.descriptor);
    descriptor.owned = false;
    Ok(Value::NONE)
}

fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if rt.fields(this).expect("I/O fields").get(1) == Value::TRUE {
        return Ok(Value::NONE);
    }
    let flush = call_method(rt, this, "flush", &[]);
    let flush_error = if flush.is_err() {
        Some(rt.take_exception())
    } else {
        None
    };
    mark_closed(rt, this);
    let file = state(&this);
    let descriptor = file.descriptor.replace(-1);
    let result = if descriptor >= 0 && file.closefd.get() {
        fd::close(rt, descriptor)
    } else {
        Ok(())
    };
    if let Err(error) = result {
        if let Some(context) = flush_error {
            let exception = rt.exception_value();
            let name = intern::intern_static(rt, "__context__")?;
            attribute::setattr(rt, exception, name, context)?;
        }
        return Err(error);
    }
    if let Some(exception) = flush_error {
        return Err(rt.raise_value(exception));
    }
    // `IOBase`'s finalizer could only find it closed until `__init__` opens it again, which
    // registers it again: withdrawn, a dead closed file is freed by the first collection
    // that finds it, as CPython's reference counting frees it.
    if !finalized(this) {
        let name = closed_name(rt)?;
        let file_io = ty(rt, &FILE_IO);
        if reads_native_closed(rt, this, name, file_io) {
            withdraw_finalizer(rt, this);
        }
    }
    Ok(Value::NONE)
}

/// For [`super::closed_until_reinit`]: whether `value` is a `FileIO` without a descriptor.
pub(super) fn is_closed(value: Value) -> bool {
    native::get::<File>(&value).is_some_and(|file| file.descriptor.get() < 0)
}

pub(super) fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::validate_payload::<File>(rt, this)?;
    Ok(Value::from_bool(state(&this).descriptor.get() < 0))
}

fn closefd(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(&this).closefd.get()))
}

fn readable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    descriptor(rt, this)?;
    Ok(Value::from_bool(state(&this).readable.get()))
}

fn writable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    descriptor(rt, this)?;
    Ok(Value::from_bool(state(&this).writable.get()))
}

fn seekable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = descriptor(rt, this)?;
    let file = state(&this);
    let value = if let Some(value) = file.seekable.get() {
        value
    } else {
        let value = fd::seek_raw(descriptor, 0, libc::SEEK_CUR).is_ok();
        file.seekable.set(Some(value));
        value
    };
    Ok(Value::from_bool(value))
}

fn fileno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = descriptor(rt, this)?;
    int::from_i64(rt, i64::from(descriptor))
}

fn isatty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(fd::isatty(descriptor(rt, this)?)))
}

/// `FileIO._isatty_open_only()`: `open()`'s line-buffering test, answered from the stat taken
/// at open for anything but a character device (no `ioctl`, as in CPython 3.15).
fn isatty_open_only(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let file = state(&this);
    if file.descriptor.get() >= 0 && file.known_not_terminal.get() {
        return Ok(Value::FALSE);
    }
    isatty(rt, this)
}

fn read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = readable_descriptor(rt, this)?;
    let length = size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    if length < 0 {
        return readall(rt, this);
    }
    // Straight into the result's payload: no intermediate buffer, one copy (the kernel's).
    let read = bytes::from_filled(rt, length as usize, |rt, payload| {
        fd::read_uninit(rt, descriptor, payload)
    })?;
    match read {
        Ok(data) => Ok(data),
        Err(errno) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => Ok(Value::NONE),
        Err(errno) => Err(fd::raise_errno(rt, errno, Value::NONE)),
    }
}

/// `readall()` as a defining-class method (3.15): any argument is refused without a count.
fn readall_method(rt: &mut Rt, this: Value, args: &[Value], _: Value) -> PyResult<Value> {
    if !args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "readall() takes no arguments"));
    }
    readall(rt, this)
}

fn readall(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = readable_descriptor(rt, this)?;
    let initial_size = state(&this).initial_size.get();
    let estimate = if initial_size > 0 {
        fd::seek_raw(descriptor, 0, libc::SEEK_CUR)
            .ok()
            .filter(|position| *position <= initial_size)
            .and_then(|position| usize::try_from(initial_size - position).ok())
            .and_then(|size| size.checked_add(1))
            .unwrap_or(DEFAULT_BUFFER_SIZE)
    } else {
        DEFAULT_BUFFER_SIZE
    };
    // Straight into the result's payload, so a large result is first touched off the GIL; a
    // file that outgrows the estimate continues in a growing buffer.
    let mut end = None;
    let first = bytes::from_filled(rt, estimate, |rt, payload| {
        let mut filled = 0;
        while filled < payload.len() {
            match fd::read_uninit(rt, descriptor, &mut payload[filled..])? {
                Ok(0) => {
                    end = Some(Ok(()));
                    break;
                }
                Ok(count) => filled += count,
                Err(errno) => {
                    end = Some(Err(errno));
                    break;
                }
            }
        }
        Ok(Ok::<usize, core::convert::Infallible>(filled))
    })?;
    let Ok(first) = first;
    match end {
        Some(Ok(())) => return Ok(first),
        Some(Err(errno)) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => {
            return Ok(if bytes::len(first) == Some(0) {
                Value::NONE
            } else {
                first
            });
        }
        Some(Err(errno)) => return Err(fd::raise_errno(rt, errno, Value::NONE)),
        None => {}
    }
    let read = bytes::len(first).unwrap_or(0);
    let mut output = Vec::<u8>::new();
    output
        .try_reserve_exact(read.saturating_mul(2).max(DEFAULT_BUFFER_SIZE))
        .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    if let Some(prefix) = Gc::<bytes::Bytes>::downcast(first) {
        output.extend_from_slice(bytes::as_bytes(&prefix));
    }
    loop {
        if output.len() == output.capacity() {
            let extra = if output.len() > 65536 {
                output.len() >> 3
            } else {
                output.len().saturating_add(256)
            }
            .max(DEFAULT_BUFFER_SIZE);
            output
                .try_reserve(extra)
                .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        }
        match fd::read_uninit(rt, descriptor, output.spare_capacity_mut())? {
            Ok(0) => return bytes::from_bytes(rt, &output),
            Ok(count) => {
                // SAFETY: read_uninit initialized count bytes after the existing prefix.
                unsafe {
                    output.set_len(output.len() + count);
                }
            }
            Err(errno) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => {
                return if output.is_empty() {
                    Ok(Value::NONE)
                } else {
                    bytes::from_bytes(rt, &output)
                };
            }
            Err(errno) => return Err(fd::raise_errno(rt, errno, Value::NONE)),
        }
    }
}

fn readinto(rt: &mut Rt, this: Value, destination: Value) -> PyResult<Value> {
    let descriptor = readable_descriptor(rt, this)?;
    let pinned = buffer::get(rt, destination, buffer::BufferFlags::WRITABLE)?.detach();
    let result = pinned.as_raw_mut().map(|mut output| {
        // SAFETY: the view stays pinned until released below, and only this read uses it.
        fd::read(rt, descriptor, unsafe { output.as_mut_slice() })
    });
    pinned.release(rt);
    match result.transpose()? {
        Some(Ok(count)) => int::from_i64(rt, count as i64),
        Some(Err(errno)) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => Ok(Value::NONE),
        Some(Err(errno)) => Err(fd::raise_errno(rt, errno, Value::NONE)),
        None => Err(rt.raise(
            Exc::BufferError,
            "memoryview: underlying buffer is not C-contiguous",
        )),
    }
}

fn write(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    let descriptor = writable_descriptor(rt, this)?;
    let pinned = buffer::get(rt, source, buffer::BufferFlags::FULL_RO)?.detach();
    let result = pinned.as_raw().map(|data| {
        // SAFETY: the view stays pinned until released below.
        fd::write(rt, descriptor, unsafe { data.as_slice() })
    });
    pinned.release(rt);
    match result.transpose()? {
        Some(Ok(count)) => int::from_i64(rt, count as i64),
        Some(Err(errno)) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => Ok(Value::NONE),
        Some(Err(errno)) => Err(fd::raise_errno(rt, errno, Value::NONE)),
        None => Err(rt.raise(
            Exc::BufferError,
            "memoryview: underlying buffer is not C-contiguous",
        )),
    }
}

fn seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = descriptor(rt, this)?;
    let offset = integer(rt, args[0])?;
    let whence = if args.len() == 1 {
        libc::SEEK_SET
    } else {
        fd::descriptor(rt, args[1])?
    };
    let position = fd::seek(rt, descriptor, offset, whence)?;
    state(&this).seekable.set(Some(true));
    int::from_i64(rt, position)
}

fn tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = descriptor(rt, this)?;
    let position = fd::seek_raw(descriptor, 0, libc::SEEK_CUR);
    if state(&this).seekable.get().is_none() {
        state(&this).seekable.set(Some(position.is_ok()));
    }
    match position {
        Ok(position) => int::from_i64(rt, position),
        Err(errno) => Err(fd::raise_errno(rt, errno, Value::NONE)),
    }
}

fn truncate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let descriptor = writable_descriptor(rt, this)?;
    let requested = args.first().copied().unwrap_or(Value::NONE);
    let length = if requested.is_none() {
        fd::seek(rt, descriptor, 0, libc::SEEK_CUR)?
    } else {
        integer(rt, requested)?
    };
    fd::truncate(rt, descriptor, length)?;
    state(&this).known_not_terminal.set(false);
    int::from_i64(rt, length)
}

fn mode_attribute(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let file = state(&this);
    let mode = if file.created.get() {
        if file.readable.get() { "xb+" } else { "xb" }
    } else if file.appending.get() {
        if file.readable.get() { "ab+" } else { "ab" }
    } else if file.readable.get() {
        match (file.writable.get(), file.truncating.get()) {
            (true, true) => "wb+",
            (true, false) => "rb+",
            (false, _) => "rb",
        }
    } else {
        "wb"
    };
    string::from_str(rt, mode)
}

fn block_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, state(&this).block_size.get() as i64)
}

fn finalizing(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(&this).finalizing.get()))
}

fn set_finalizing(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete numeric/char attribute"));
    };
    if !rt.is_exact(value, BuiltinType::Bool) {
        return Err(rt.raise(Exc::TypeError, "attribute value type must be bool"));
    }
    state(&this).finalizing.set(value == Value::TRUE);
    Ok(())
}

fn getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = rt.type_of(this).qualname.get();
    let name = Gc::<string::Str>::downcast(name).expect("type name");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot pickle '{}' instances", *name),
    ))
}

fn file_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = rt.repr_guard(this, |rt| {
        let name = rt.type_name(this);
        if state(&this).descriptor.get() < 0 {
            return string::from_str(rt, &format!("<{name} [closed]>"));
        }
        let key = intern::intern_static(rt, "name")?;
        let label = attribute::getattr_opt(rt, this, key)?;
        let mode = mode_attribute(rt, this)?;
        let mode = Gc::<string::Str>::downcast(mode).expect("mode");
        let closefd = if state(&this).closefd.get() {
            "True"
        } else {
            "False"
        };
        let label = match label {
            Some(value) => {
                let value = repr::repr(rt, value)?;
                format!(
                    "name={}",
                    *Gc::<string::Str>::downcast(value).expect("repr string")
                )
            }
            None => format!("fd={}", state(&this).descriptor.get()),
        };
        string::from_str(
            rt,
            &format!("<{name} {label} mode='{}' closefd={closefd}>", *mode),
        )
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, "..."),
    }
}

fn dealloc_warn(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    let file = state(&this);
    if file.standard_stream.get() || file.descriptor.get() < 0 || !file.closefd.get() {
        return Ok(Value::NONE);
    }
    let result = (|| {
        let rendered = repr::repr(rt, source)?;
        let rendered = Gc::<string::Str>::downcast(rendered).expect("repr string");
        let message = format!("unclosed file {}", *rendered);
        // SAFETY: every native I/O method receives its VmThread runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let category = vm.rt.ty(BuiltinType::ResourceWarning).value(&vm.rt);
        crate::stdlib::warnings::warn_with_source(vm, category, &message, 1, source)
    })();
    if result.is_err() {
        let exception = rt.take_exception();
        let message = if let Ok(rendered) = repr::repr(rt, this) {
            let rendered = Gc::<string::Str>::downcast(rendered).expect("repr string");
            format!("Exception ignored while finalizing file {}", *rendered)
        } else {
            rt.clear_exception();
            "Exception ignored while finalizing file".to_owned()
        };
        rt.report_unraisable(exception, Value::NONE, &message);
    }
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", io_keywords!(File, init)),
    MethodDef::method("__repr__", io_noargs!(File, file_repr)),
    MethodDef::method("__getstate__", io_noargs!(File, getstate)),
    MethodDef::method("close", io_noargs!(File, close)),
    MethodDef::getter("closed", closed),
    MethodDef::getter("closefd", io_get!(File, closefd)),
    MethodDef::getter("mode", io_get!(File, mode_attribute)),
    MethodDef::getter("_blksize", io_get!(File, block_size)),
    MethodDef::getset(
        "_finalizing",
        io_get!(File, finalizing),
        io_set!(File, set_finalizing),
    ),
    MethodDef::method("_dealloc_warn", io_onearg!(File, dealloc_warn)),
    MethodDef::method("_isatty_open_only", io_noargs!(File, isatty_open_only)),
    MethodDef::method("fileno", io_noargs!(File, fileno)),
    MethodDef::method("isatty", io_noargs!(File, isatty)),
    MethodDef::method("readable", io_noargs!(File, readable)),
    MethodDef::method("writable", io_noargs!(File, writable)),
    MethodDef::method("seekable", io_noargs!(File, seekable)),
    MethodDef::method("read", io_positional!(File, 0, 1, read)),
    MethodDef::method("readall", io_keywords!(File, readall_method)),
    MethodDef::method("readinto", io_onearg!(File, readinto)),
    MethodDef::method("write", io_onearg!(File, write)),
    MethodDef::method("seek", io_positional!(File, 1, 2, seek)),
    MethodDef::method("tell", io_noargs!(File, tell)),
    MethodDef::method("truncate", io_positional!(File, 0, 1, truncate)),
];
