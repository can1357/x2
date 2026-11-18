//! In-memory binary and Unicode streams, including independently pinned buffer exports.
//!
//! `BytesIO` shares immutable bytes until a write or buffer acquisition detaches them.
//! Export leases own the Rust backing storage independently of GC sweep order.
//! `StringIO` positions count Unicode code points, including lone surrogates; its newline
//! policy translates on writes and records universal-newline history immediately.

use core::cell::{Cell, RefCell};
use std::rc::Rc;

use abi::Value;
use gc::Tracer;
use objects::buffer::{
    self, BufferAccess, BufferExport, BufferFlags, BufferLease, BufferProcs, ExportCounter,
};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, ValueCell,
    attrs, bytes, dict, int, list, native, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

/// Registry identity of `_io.BytesIO`.
pub static BYTES_IO: TypeKey = TypeKey::new("_io.BytesIO");
/// Registry identity of `_io.StringIO`.
pub static STRING_IO: TypeKey = TypeKey::new("_io.StringIO");
/// Registry identity of the private `BytesIO` memoryview exporter.
pub static BYTES_IO_BUFFER: TypeKey = TypeKey::new("_io._BytesIOBuffer");

struct ByteStorage {
    data: RefCell<Vec<u8>>,
    exports: Rc<ExportCounter>,
}
struct BytesIo {
    storage: Rc<ByteStorage>,
    snapshot: ValueCell,
    allocated: Cell<usize>,
    position: Cell<usize>,
    closed: Cell<bool>,
}
// SAFETY: the immutable snapshot edge is traced; destruction only frees Rust storage.
unsafe impl native::NativeObject for BytesIo {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.snapshot.get());
    }
    fn external_bytes(&self) -> usize {
        self.storage.data.borrow().capacity()
    }
}
struct BytesIoBuffer {
    owner: Value,
}
// SAFETY: the only Python edge is reported; destruction touches no Python object.
unsafe impl native::NativeObject for BytesIoBuffer {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner);
    }
}
struct ByteLease {
    _storage: Rc<ByteStorage>,
    _counter: Rc<dyn BufferLease>,
}
// SAFETY: both fields own independent Rust resources, with no hidden GC pointers.
unsafe impl BufferLease for ByteLease {}

#[derive(Clone, Copy)]
enum Newline {
    Universal,
    Preserve,
    Lf,
    Cr,
    CrLf,
}
struct StringIo {
    data: RefCell<Vec<u32>>,
    position: Cell<usize>,
    newline: Cell<Newline>,
    seen: Cell<u8>,
    closed: Cell<bool>,
    initialized: Cell<bool>,
}
// SAFETY: code points and scalar cells contain no Python edges.
unsafe impl native::NativeObject for StringIo {
    fn external_bytes(&self) -> usize {
        self.data.borrow().capacity() * size_of::<u32>()
    }
}

fn binary(this: &Value) -> &BytesIo {
    native::get(this).expect("BytesIO descriptor receiver")
}
fn text(this: &Value) -> &StringIo {
    native::get(this).expect("StringIO descriptor receiver")
}
fn binary_live(rt: &mut Rt, this: Value) -> PyResult<()> {
    if binary(&this).closed.get() {
        Err(rt.raise(Exc::ValueError, "I/O operation on closed file."))
    } else {
        Ok(())
    }
}
fn text_live(rt: &mut Rt, this: Value) -> PyResult<()> {
    let stream = text(&this);
    if !stream.initialized.get() {
        Err(rt.raise(Exc::ValueError, "I/O operation on uninitialized object"))
    } else if stream.closed.get() {
        Err(rt.raise(Exc::ValueError, "I/O operation on closed file"))
    } else {
        Ok(())
    }
}
/// Refuses a change of the buffer while a reachable view of it exists (unreachable views are
/// collected first, ADR 0120).
fn unexported(rt: &mut Rt, this: Value) -> PyResult<()> {
    if binary(&this).storage.exports.held(rt) != 0 {
        Err(rt.raise(
            Exc::BufferError,
            "Existing exports of data: object cannot be re-sized",
        ))
    } else {
        Ok(())
    }
}
fn reserve<T>(rt: &mut Rt, data: &mut Vec<T>, length: usize) -> PyResult<()> {
    if length > isize::MAX as usize / size_of::<T>() {
        return Err(rt.raise(Exc::OverflowError, "new position too large"));
    }
    if length > data.len() {
        data.try_reserve(length - data.len())
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    }
    Ok(())
}
fn count(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if value.is_missing() || value.is_none() {
        return Ok(-1);
    }
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
        && rt.type_of(value).slot(objects::Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument should be integer or None, not '{}'",
                rt.type_name(value)
            ),
        ));
    }
    let index = objects::number::index(rt, value)?;
    int::to_i64(index)
        .map(|value| value as isize)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                format!(
                    "cannot fit '{}' into an index-sized integer",
                    rt.type_name(value)
                ),
            )
        })
}
fn optional(args: &[Value]) -> Value {
    args.first().copied().unwrap_or(Value::MISSING)
}

fn binary_span(this: &Value) -> (*const u8, usize) {
    let stream = binary(this);
    if let Some(snapshot) = Gc::<bytes::Bytes>::downcast(stream.snapshot.get()) {
        let data = bytes::as_bytes(&snapshot);
        (data.as_ptr(), data.len())
    } else {
        let data = stream.storage.data.borrow();
        (data.as_ptr(), data.len())
    }
}
fn materialize(rt: &mut Rt, this: Value) -> PyResult<()> {
    let stream = binary(&this);
    let snapshot = stream.snapshot.get();
    if !snapshot.is_missing() {
        let (pointer, length) = binary_span(&this);
        let mut output = Vec::new();
        reserve(rt, &mut output, length)?;
        // SAFETY: the rooted snapshot is immutable and remains alive through the copy.
        output.extend_from_slice(unsafe { core::slice::from_raw_parts(pointer, length) });
        *stream.storage.data.borrow_mut() = output;
        stream.allocated.set(length);
        stream.snapshot.set_immediate(Value::MISSING);
        super::sync_payload::<BytesIo>(rt, this)?;
    }
    Ok(())
}
fn seek_integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let index = objects::number::index(rt, value)?;
    int::to_i64(index).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })
}
fn whence_integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let index = objects::number::index(rt, value)?;
    int::to_i64(index)
        .and_then(|value| i32::try_from(value).ok())
        .map(i64::from)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn bytes_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("BytesIO class");
    let empty = rt.consts.empty_bytes;
    let stream = native::alloc(
        rt,
        class,
        BytesIo {
            storage: Rc::new(ByteStorage {
                data: RefCell::new(Vec::new()),
                exports: Rc::new(ExportCounter::new()),
            }),
            snapshot: ValueCell::new(empty),
            allocated: Cell::new(0),
            position: Cell::new(0),
            closed: Cell::new(false),
        },
    )?;
    // An exact BytesIO's `__del__` (IOBase's) only closes it: dropping its buffer, which
    // releasing the payload does too, and nothing a program can see once the stream is
    // unreachable (its views pin it, so no export is live then). Registered, every dead
    // stream would survive a collection with its buffer, promoted into the old generation;
    // subclasses may override `close` or `__del__` and keep the finalizer.
    if class == super::ty(rt, &BYTES_IO) {
        rt.unregister_finalizer(stream);
    }
    Ok(stream)
}
fn bytes_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [initial] = super::bind(rt, "BytesIO", args, names, ["initial_bytes"], 0, 1)?;
    unexported(rt, this)?;
    // Clear first: CPython leaves an empty, open stream when conversion fails.
    *binary(&this).storage.data.borrow_mut() = Vec::new();
    binary(&this).snapshot.set(
        rt,
        Gc::<native::Native>::downcast(this).expect("BytesIO object"),
        rt.consts.empty_bytes,
    );
    binary(&this).allocated.set(0);
    binary(&this).closed.set(false);
    super::mark_open(rt, this);
    binary(&this).position.set(0);
    if !initial.is_missing() && !initial.is_none() && rt.is_exact(initial, BuiltinType::Bytes) {
        binary(&this).snapshot.set(
            rt,
            Gc::<native::Native>::downcast(this).expect("BytesIO object"),
            initial,
        );
    } else if !initial.is_missing() && !initial.is_none() {
        super::sync_payload::<BytesIo>(rt, this)?;
        let mut view = buffer::get(rt, initial, BufferFlags::SIMPLE)?;
        let data = view.to_vec()?;
        drop(view);
        unexported(rt, this)?;
        binary(&this)
            .allocated
            .set(if data.is_empty() { 0 } else { data.len() + 1 });
        binary(&this).snapshot.set_immediate(Value::MISSING);
        *binary(&this).storage.data.borrow_mut() = data;
    }
    Ok(Value::NONE)
}
pub(super) fn bytes_closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::validate_payload::<BytesIo>(rt, this)?;
    Ok(Value::from_bool(binary(&this).closed.get()))
}
fn bytes_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    unexported(rt, this)?;
    let stream = binary(&this);
    stream.closed.set(true);
    *stream.storage.data.borrow_mut() = Vec::new();
    stream.snapshot.set_immediate(Value::MISSING);
    stream.allocated.set(0);
    super::mark_closed(rt, this);
    Ok(Value::NONE)
}
fn bytes_capability(rt: &mut Rt, this: Value) -> PyResult<Value> {
    binary_live(rt, this)?;
    Ok(Value::TRUE)
}
fn bytes_flush(rt: &mut Rt, this: Value) -> PyResult<Value> {
    binary_live(rt, this)?;
    Ok(Value::NONE)
}
fn bytes_isatty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    binary_live(rt, this)?;
    Ok(Value::FALSE)
}
fn bytes_tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    binary_live(rt, this)?;
    int::from_i64(rt, binary(&this).position.get() as i64)
}
fn bytes_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    binary_live(rt, this)?;
    let snapshot = binary(&this).snapshot.get();
    if !snapshot.is_missing() {
        // Shared with the caller from now on, as CPython's buffer is after `getvalue()`.
        binary(&this).allocated.set(0);
        return Ok(snapshot);
    }
    let (pointer, length) = binary_span(&this);
    // SAFETY: bytes construction does not run Python or mutate this rooted storage.
    let value = bytes::from_bytes(rt, unsafe { core::slice::from_raw_parts(pointer, length) })?;
    if binary(&this).storage.exports.active() == 0 {
        binary(&this).snapshot.set(
            rt,
            Gc::<native::Native>::downcast(this).expect("BytesIO object"),
            value,
        );
        *binary(&this).storage.data.borrow_mut() = Vec::new();
        binary(&this).allocated.set(0);
    }
    Ok(value)
}
fn bytes_read_common(rt: &mut Rt, this: Value, args: &[Value], line: bool) -> PyResult<Value> {
    let limit = count(rt, optional(args))?;
    binary_live(rt, this)?;
    let stream = binary(&this);
    let (pointer, length, end) = {
        let (pointer, length) = binary_span(&this);
        // SAFETY: this scope neither allocates nor runs Python; the stream is rooted.
        let data = unsafe { core::slice::from_raw_parts(pointer, length) };
        let start = stream.position.get().min(data.len());
        let mut end = if limit < 0 {
            data.len()
        } else {
            start.saturating_add(limit as usize).min(data.len())
        };
        if line && let Some(index) = data[start..end].iter().position(|byte| *byte == b'\n') {
            end = start + index + 1;
        }
        (data.as_ptr().wrapping_add(start), end - start, end)
    };
    let result = if binary(&this).position.get() == 0 && end == binary_span(&this).1 {
        bytes_value(rt, this)?
    } else {
        // SAFETY: bytes construction only allocates and copies; it never reenters this stream.
        bytes::from_bytes(rt, unsafe { core::slice::from_raw_parts(pointer, length) })?
    };
    if length != 0 {
        binary(&this).position.set(end);
    }
    Ok(result)
}
fn bytes_read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    bytes_read_common(rt, this, args, false)
}
fn bytes_readline(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    bytes_read_common(rt, this, args, true)
}
/// `BytesIO.readlines(size)`, CPython's `_io_BytesIO_readlines_impl`: lines read directly (a
/// subclass's `readline` and `__next__` are not consulted) until their total length reaches
/// a positive `size`.
fn bytes_readlines(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    binary_live(rt, this)?;
    let size = optional(args);
    let limit = if size.is_missing() || size.is_none() {
        -1
    } else if rt.has_type_flags(size, TypeFlags::INT_SUBCLASS) {
        crate::stdlib::clinic::ssize(rt, size, -1)?
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("integer argument expected, got '{}'", rt.type_name(size)),
        ));
    };
    let result = list::from_slice(rt, &[])?;
    let lines = Gc::<list::List>::exact(result).expect("list");
    let mut total = 0usize;
    loop {
        let line = bytes_read_common(rt, this, &[], true)?;
        let length = bytes::len(line).unwrap_or(0);
        if length == 0 {
            break;
        }
        list::append(rt, lines, line)?;
        total = total.saturating_add(length);
        if limit > 0 && total >= limit.unsigned_abs() {
            break;
        }
    }
    Ok(result)
}
/// `BytesIO.__next__`, CPython's `bytesio_iternext`: the next line read directly (a
/// subclass's `readline` is not consulted); an empty line ends the iteration.
fn bytes_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let line = bytes_read_common(rt, this, &[], true)?;
    if bytes::len(line) == Some(0) {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    Ok(line)
}
fn bytes_readinto(rt: &mut Rt, this: Value, target: Value) -> PyResult<Value> {
    // Acquire before testing closed: exporters may run Python and mutate this stream.
    let acquired = buffer::get(rt, target, BufferFlags::FULL_RO);
    if acquired.is_err() {
        drop(acquired);
        if rt.catch(Exc::TypeError) || rt.catch(Exc::BufferError) {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "readinto() argument must be read-write bytes-like object, not {}",
                    rt.type_name(target)
                ),
            ));
        }
        return Err(rt.raised());
    }
    let mut view = acquired?;
    if view.readonly() || !view.c_contiguous() {
        drop(view);
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "readinto() argument must be read-write bytes-like object, not {}",
                rt.type_name(target)
            ),
        ));
    }
    // The guard exclusively borrows Rt; record stream status without raising until drop.
    let closed = binary(&this).closed.get();
    let copied = if closed {
        None
    } else if let Some(output) = view.as_mut_slice() {
        let stream = binary(&this);
        let (pointer, size) = binary_span(&this);
        let start = stream.position.get().min(size);
        let length = output.len().min(size - start);
        // SAFETY: both spans are live for length bytes, and copy permits overlap
        // when the writable destination exports this same stream.
        unsafe { core::ptr::copy(pointer.add(start), output.as_mut_ptr(), length) };
        if length != 0 {
            stream.position.set(start + length);
        }
        Some(length)
    } else {
        None
    };
    drop(view);
    if closed {
        binary_live(rt, this)?;
    }
    let Some(length) = copied else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "readinto() argument must be read-write bytes-like object, not {}",
                rt.type_name(target)
            ),
        ));
    };
    int::from_i64(rt, length as i64)
}
fn bytes_write(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    let stream = binary(&this);
    if rt.is_exact(source, BuiltinType::Bytes)
        && !stream.closed.get()
        && stream.storage.exports.active() == 0
        && stream.position.get() == 0
        && stream.allocated.get() == 0
        && binary_span(&this).1 == 0
    {
        let data = Gc::<bytes::Bytes>::downcast(source).expect("exact bytes");
        let length = bytes::as_bytes(&data).len();
        if length > 1 {
            // Bytes written into a fresh, empty stream become its snapshot, as `initial_bytes`
            // do: `getvalue()` (a pipe message read whole) then returns them without a copy,
            // and the next change copies them out. The size is the buffer CPython's resize
            // would allocate (`resize_buffer` from nothing), for `__sizeof__`.
            stream.snapshot.set(
                rt,
                Gc::<native::Native>::downcast(this).expect("BytesIO object"),
                source,
            );
            stream.allocated.set(length + 1);
            stream.position.set(length);
            return int::from_i64(rt, length as i64);
        }
    }
    // Unreachable views of this stream give their exports back first (ADR 0120); the
    // source's own export, taken next, still counts in `bytes_write_span`.
    binary(&this).storage.exports.held(rt);
    buffer::with_contiguous_export(rt, source, |rt, span| {
        // SAFETY: `span` is pinned for this call; no Python runs while copying its bytes.
        let input = unsafe { &*span };
        let length = input.len();
        let result = bytes_write_span(&this, input);
        // Charge growth before exporting code's release callback can run.
        super::sync_payload::<BytesIo>(rt, this)?;
        if let Err((exception, message)) = result {
            return Err(if message.is_empty() {
                rt.raise(exception, ErrArg::Empty)
            } else {
                rt.raise(exception, message)
            });
        }
        int::from_i64(rt, length as i64)
    })
}

fn bytes_write_span(this: &Value, input: &[u8]) -> Result<(), (Exc, &'static str)> {
    let length = input.len();
    let stream = binary(this);
    // Keep the export alive until the copy is complete. In particular, a source
    // exporting this very stream must prohibit a write even when it is empty.
    if stream.closed.get() {
        Err((Exc::ValueError, "I/O operation on closed file."))
    } else if stream.storage.exports.active() != 0 {
        Err((
            Exc::BufferError,
            "Existing exports of data: object cannot be re-sized",
        ))
    } else if let Some(end) = stream
        .position
        .get()
        .checked_add(length)
        .filter(|n| isize::try_from(*n).is_ok())
    {
        if length == 0 {
            Ok(())
        } else {
            let position = stream.position.get();
            let (pointer, size) = binary_span(this);
            let mut output = stream.storage.data.borrow_mut();
            let required = end.max(size);
            let additional = required.saturating_sub(output.len());
            if output.try_reserve(additional).is_err() {
                Err((Exc::MemoryError, ""))
            } else {
                if !stream.snapshot.get().is_missing() {
                    // SAFETY: this rooted immutable snapshot is disjoint from the
                    // vector; no Python or GC allocation occurs while copying it.
                    output.extend_from_slice(unsafe { core::slice::from_raw_parts(pointer, size) });
                    stream.snapshot.set_immediate(Value::MISSING);
                    stream.allocated.set(size);
                }
                let allocated = stream.allocated.get();
                if end > allocated {
                    let capacity = if end <= allocated.saturating_add(allocated / 8) {
                        end.saturating_add(end / 8)
                            .saturating_add(if end < 9 { 3 } else { 6 })
                    } else {
                        end + 1
                    };
                    stream.allocated.set(capacity);
                }
                if end > output.len() {
                    output.resize(end, 0);
                }
                output[position..end].copy_from_slice(input);
                stream.position.set(end);
                Ok(())
            }
        }
    } else {
        Err((Exc::OverflowError, "new position too large"))
    }
}
fn bytes_seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let offset = seek_integer(rt, args[0])?;
    let whence = if args.len() > 1 {
        whence_integer(rt, args[1])?
    } else {
        0
    };
    binary_live(rt, this)?;
    let stream = binary(&this);
    let base = match whence {
        0 => {
            if offset < 0 {
                return Err(rt.raise(Exc::ValueError, format!("negative seek value {offset}")));
            }
            0
        }
        1 => stream.position.get(),
        2 => binary_span(&this).1,
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                format!("invalid whence ({whence}, should be 0, 1 or 2)"),
            ));
        }
    };
    let position = (base as i128 + i128::from(offset)).max(0);
    if position > isize::MAX as i128 {
        return Err(rt.raise(Exc::OverflowError, "new position too large"));
    }
    stream.position.set(position as usize);
    int::from_i64(rt, position as i64)
}
fn bytes_truncate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    binary_live(rt, this)?;
    unexported(rt, this)?;
    let value = optional(args);
    let length = if value.is_missing() || value.is_none() {
        binary(&this).position.get() as i64
    } else {
        super::integer(rt, value)?
    };
    binary_live(rt, this)?;
    unexported(rt, this)?;
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, format!("negative size value {length}")));
    }
    if (length as usize) < binary_span(&this).1 {
        materialize(rt, this)?;
        let allocated = binary(&this).allocated.get();
        if (length as usize) < allocated / 2 {
            binary(&this).allocated.set(length as usize + 1);
        }
        binary(&this)
            .storage
            .data
            .borrow_mut()
            .truncate(length as usize);
    }
    int::from_i64(rt, length)
}
fn bytes_getbuffer(rt: &mut Rt, this: Value) -> PyResult<Value> {
    binary_live(rt, this)?;
    materialize(rt, this)?;
    let class = super::ty(rt, &BYTES_IO_BUFFER);
    let owner = native::alloc(rt, class, BytesIoBuffer { owner: this })?;
    let view = buffer::memoryview(rt, owner)?;
    // The view pins the BytesIO, whose finalizer (a subclass's) closes it: finalized views
    // release their export first (referrers first), so closing never meets a live export, at
    // exit as in a collection; `release()` withdraws the registration. An exact BytesIO has
    // no finalizer (`bytes_new`), so its views need none either.
    if rt.type_of(this) != super::ty(rt, &BYTES_IO) {
        rt.register_finalizer(view);
    }
    Ok(view)
}
unsafe fn export_bytes(rt: &mut Rt, this: Value, _: BufferFlags) -> PyResult<BufferExport> {
    super::validate_payload::<BytesIoBuffer>(rt, this)?;
    let owner = native::get::<BytesIoBuffer>(&this)
        .expect("_BytesIOBuffer receiver")
        .owner;
    super::validate_payload::<BytesIo>(rt, owner)?;
    binary_live(rt, owner)?;
    materialize(rt, owner)?;
    let storage = Rc::clone(&binary(&owner).storage);
    let (pointer, length) = {
        let mut data = storage.data.borrow_mut();
        (data.as_mut_ptr(), data.len())
    };
    let counter = ExportCounter::acquire(&storage.exports);
    let lease: Rc<dyn BufferLease> = Rc::new(ByteLease {
        _storage: storage,
        _counter: counter,
    });
    // SAFETY: lease independently owns the backing vector and pins all resizing and
    // writes through BytesIO; memoryview alone mutates these bytes while exported.
    Ok(unsafe { BufferExport::bytes(pointer, length, BufferAccess::Writable, Some(lease)) })
}
static BUFFER_PROCS: BufferProcs = BufferProcs { get: export_bytes };
fn buffer_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "cannot create '_io._BytesIOBuffer' instances",
    ))
}

fn state_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match attrs::existing_dict(rt, this) {
        Some(namespace) => dict::copy(rt, namespace),
        None => Ok(Value::NONE),
    }
}
fn restore_dict(rt: &mut Rt, this: Value, state: Value, ordinal: &str) -> PyResult<()> {
    if state.is_none() {
        return Ok(());
    }
    if Gc::<dict::Dict>::downcast(state).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{ordinal} item of state should be a dict, got a {}",
                rt.type_name(state)
            ),
        ));
    }
    let target = attrs::instance_dict(rt, this)?.expect("IO dictionary layout");
    dict::update_mapping(rt, target, state)
}
fn state_tuple(rt: &mut Rt, state: Value, name: &str, length: usize) -> PyResult<Gc<tuple::Tuple>> {
    if let Some(tuple) = Gc::<tuple::Tuple>::downcast(state)
        && tuple::len(tuple) >= length
    {
        return Ok(tuple);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "_io.{name}.__setstate__ argument should be {length}-tuple, got {}",
            rt.type_name(state)
        ),
    ))
}
fn state_position(rt: &mut Rt, value: Value, ordinal: &str) -> PyResult<usize> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let connector = if ordinal == "third" { "got" } else { "not" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{ordinal} item of state must be an integer, {connector} {}",
                rt.type_name(value)
            ),
        ));
    }
    let position = seek_integer(rt, value)?;
    if position < 0 {
        return Err(rt.raise(Exc::ValueError, "position value cannot be negative"));
    }
    Ok(position as usize)
}
fn bytes_getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = bytes_value(rt, this)?;
    super::sync_payload::<BytesIo>(rt, this)?;
    let position = bytes_tell(rt, this)?;
    let namespace = state_dict(rt, this)?;
    tuple::from_slice(rt, &[value, position, namespace])
}
fn bytes_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let state = state_tuple(rt, state, "BytesIO", 3)?;
    binary_live(rt, this)?;
    unexported(rt, this)?;
    bytes_init(rt, this, &[tuple::item(state, 0)], Value::NONE)?;
    super::sync_payload::<BytesIo>(rt, this)?;
    let position = state_position(rt, tuple::item(state, 1), "second")?;
    binary(&this).position.set(position);
    restore_dict(rt, this, tuple::item(state, 2), "third")?;
    Ok(Value::NONE)
}
fn bytes_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let stream = binary(&this);
    let size = 64
        + if stream.allocated.get() == 0 {
            0
        } else {
            33 + stream.allocated.get()
        };
    int::from_i64(rt, size as i64)
}

fn text_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("StringIO class");
    let stream = native::alloc(
        rt,
        class,
        StringIo {
            data: RefCell::new(Vec::new()),
            position: Cell::new(0),
            newline: Cell::new(Newline::Lf),
            seen: Cell::new(0),
            closed: Cell::new(false),
            initialized: Cell::new(false),
        },
    )?;
    // As for an exact BytesIO ([`bytes_new`]): IOBase's `__del__` would only drop the text,
    // which releasing the payload does too. CPython's `stringio_dealloc` does not finalize
    // either (only its cycle collector does, for cyclic garbage). Subclasses keep the
    // finalizer.
    if class == super::ty(rt, &STRING_IO) {
        rt.unregister_finalizer(stream);
    }
    Ok(stream)
}
fn parse_newline(rt: &mut Rt, value: Value) -> PyResult<Newline> {
    if value.is_missing() {
        return Ok(Newline::Lf);
    }
    if value.is_none() {
        return Ok(Newline::Universal);
    }
    let Some(value_str) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("newline must be str or None, not {}", rt.type_name(value)),
        ));
    };
    // CPython's C-string newline argument stops at embedded NULs.
    let mut points = string::code_points(value_str).take_while(|point| *point != 0);
    match (points.next(), points.next(), points.next()) {
        (None, None, None) => Ok(Newline::Preserve),
        (Some(10), None, None) => Ok(Newline::Lf),
        (Some(13), None, None) => Ok(Newline::Cr),
        (Some(13), Some(10), None) => Ok(Newline::CrLf),
        _ => {
            let repr = objects::repr::repr(rt, value)?;
            let repr = Gc::<string::Str>::downcast(repr).expect("newline repr");
            let repr: String = string::code_points(repr)
                .filter_map(char::from_u32)
                .collect();
            Err(rt.raise(Exc::ValueError, format!("illegal newline value: {repr}")))
        }
    }
}
fn points(rt: &mut Rt, value: Value, constructor: bool) -> PyResult<Vec<u32>> {
    let value = text_argument(rt, value, constructor)?;
    let mut result = Vec::new();
    reserve(rt, &mut result, string::len(value))?;
    result.extend(string::code_points(value));
    Ok(result)
}

fn text_argument(rt: &mut Rt, value: Value, constructor: bool) -> PyResult<Gc<string::Str>> {
    if let Some(value) = Gc::<string::Str>::downcast(value) {
        return Ok(value);
    }
    let message = if constructor {
        format!(
            "initial_value must be str or None, not {}",
            rt.type_name(value)
        )
    } else {
        format!("string argument expected, got '{}'", rt.type_name(value))
    };
    Err(rt.raise(Exc::TypeError, message))
}
fn translate(rt: &mut Rt, mut input: Vec<u32>, newline: Newline) -> PyResult<(Vec<u32>, u8)> {
    if matches!(newline, Newline::Lf) {
        return Ok((input, 0));
    }
    if matches!(newline, Newline::Cr) {
        for point in &mut input {
            if *point == 10 {
                *point = 13;
            }
        }
        return Ok((input, 0));
    }
    if matches!(newline, Newline::CrLf) {
        let length = input
            .len()
            .checked_add(input.iter().filter(|point| **point == 10).count())
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        reserve(rt, &mut input, length)?;
        let original = input.len();
        input.resize(length, 0);
        let mut output = length;
        for index in (0..original).rev() {
            let point = input[index];
            output -= 1;
            input[output] = point;
            if point == 10 {
                output -= 1;
                input[output] = 13;
            }
        }
        return Ok((input, 0));
    }
    let mut seen = 0;
    let mut index = 0;
    let mut output = 0;
    while index < input.len() {
        let point = input[index];
        if point == 13 {
            let pair = input.get(index + 1) == Some(&10);
            seen |= if pair { 4 } else { 1 };
            if matches!(newline, Newline::Universal) {
                input[output] = 10;
                output += 1;
                index += if pair { 2 } else { 1 };
                continue;
            }
            index += if pair { 2 } else { 1 };
        } else {
            if point == 10 {
                seen |= 2;
            }
            index += 1;
        }
        if matches!(newline, Newline::Universal) {
            input[output] = point;
            output += 1;
        }
    }
    if matches!(newline, Newline::Universal) {
        input.truncate(output);
    }
    Ok((input, seen))
}
fn text_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [initial, newline] = super::bind(
        rt,
        "StringIO",
        args,
        names,
        ["initial_value", "newline"],
        0,
        2,
    )?;
    let newline = parse_newline(rt, newline)?;
    let input = if initial.is_missing() || initial.is_none() {
        Vec::new()
    } else {
        points(rt, initial, true)?
    };
    let (data, seen) = translate(rt, input, newline)?;
    let stream = text(&this);
    *stream.data.borrow_mut() = data;
    stream.position.set(0);
    stream.newline.set(newline);
    stream.seen.set(seen);
    stream.closed.set(false);
    stream.initialized.set(true);
    super::mark_open(rt, this);
    Ok(Value::NONE)
}
fn text_closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let stream = text(&this);
    if !stream.initialized.get() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on uninitialized object"));
    }
    Ok(if stream.closed.get() {
        Value::TRUE
    } else {
        Value::FALSE
    })
}
fn text_close(rt: &Rt, this: Value) -> PyResult<Value> {
    let stream = text(&this);
    stream.closed.set(true);
    *stream.data.borrow_mut() = Vec::new();
    super::mark_closed(rt, this);
    Ok(Value::NONE)
}
const fn text_flush(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}
fn text_capability(rt: &mut Rt, this: Value) -> PyResult<Value> {
    text_live(rt, this)?;
    Ok(Value::TRUE)
}
fn text_line_buffering(rt: &mut Rt, this: Value) -> PyResult<Value> {
    text_live(rt, this)?;
    Ok(Value::FALSE)
}
fn text_tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    text_live(rt, this)?;
    int::from_i64(rt, text(&this).position.get() as i64)
}
fn text_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    text_live(rt, this)?;
    let (pointer, length) = {
        let data = text(&this).data.borrow();
        (data.as_ptr(), data.len())
    };
    // SAFETY: rooted backing vector is unchanged by string construction, which never runs Python.
    string::from_code_points(rt, unsafe { core::slice::from_raw_parts(pointer, length) })
}
fn text_read_common(rt: &mut Rt, this: Value, args: &[Value], line: bool) -> PyResult<Value> {
    let limit = count(rt, optional(args))?;
    text_live(rt, this)?;
    let stream = text(&this);
    let (pointer, length, end) = {
        let data = stream.data.borrow();
        let start = stream.position.get().min(data.len());
        let mut end = if limit < 0 {
            data.len()
        } else {
            start.saturating_add(limit as usize).min(data.len())
        };
        if line {
            let mut index = start;
            while index < end {
                let width = match stream.newline.get() {
                    Newline::Lf | Newline::Universal if data[index] == 10 => 1,
                    Newline::Cr if data[index] == 13 => 1,
                    Newline::CrLf
                        if data[index] == 13
                            && data.get(index + 1) == Some(&10)
                            && index + 1 < end =>
                    {
                        2
                    }
                    Newline::Preserve if data[index] == 10 => 1,
                    Newline::Preserve if data[index] == 13 => {
                        if data.get(index + 1) == Some(&10) && index + 1 < end {
                            2
                        } else {
                            1
                        }
                    }
                    _ => 0,
                };
                if width != 0 {
                    end = index + width;
                    break;
                }
                index += 1;
            }
        }
        (data.as_ptr().wrapping_add(start), end - start, end)
    };
    // SAFETY: allocating the result cannot reenter or resize the rooted stream.
    let result =
        string::from_code_points(rt, unsafe { core::slice::from_raw_parts(pointer, length) })?;
    if length != 0 {
        text(&this).position.set(end);
    }
    Ok(result)
}
fn text_read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    text_read_common(rt, this, args, false)
}
fn text_readline(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    text_read_common(rt, this, args, true)
}
/// `StringIO.__next__`, CPython's `stringio_iternext`: an exact `StringIO` reads its next
/// line directly, a subclass through its `readline`; an empty line ends the iteration.
fn text_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let line = if rt.type_of(this) == super::ty(rt, &STRING_IO) {
        text_read_common(rt, this, &[], true)?
    } else {
        let line = super::call_method(rt, this, "readline", &[])?;
        if Gc::<string::Str>::downcast(line).is_none() {
            return Err(rt.raise(
                Exc::OSError,
                format!(
                    "readline() should have returned a str object, not '{}'",
                    rt.type_name(line)
                ),
            ));
        }
        line
    };
    match Gc::<string::Str>::downcast(line) {
        Some(text) if string::len(text) == 0 => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
        _ => Ok(line),
    }
}
fn text_write(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let input = text_argument(rt, value, false)?;
    text_live(rt, this)?;
    let length = string::len(input);
    let stream = text(&this);
    let newline = stream.newline.get();
    if matches!(newline, Newline::Lf) {
        write_text_points(rt, this, stream, length, string::code_points(input))?;
    } else {
        let mut points = Vec::new();
        reserve(rt, &mut points, length)?;
        points.extend(string::code_points(input));
        let (output, seen) = translate(rt, points, newline)?;
        stream.seen.set(stream.seen.get() | seen);
        write_text_points(rt, this, stream, output.len(), output.into_iter())?;
    }
    int::from_i64(rt, length as i64)
}

fn write_text_points(
    rt: &mut Rt,
    this: Value,
    stream: &StringIo,
    length: usize,
    mut points: impl Iterator<Item = u32>,
) -> PyResult<()> {
    if length == 0 {
        return Ok(());
    }
    let position = stream.position.get();
    let end = position
        .checked_add(length)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "new position too large"))?;
    let grew = {
        let mut data = stream.data.borrow_mut();
        let capacity = data.capacity();
        reserve(rt, &mut data, end)?;
        if position > data.len() {
            data.resize(position, 0);
        }
        let overwrite = end.min(data.len());
        for (slot, point) in data[position..overwrite].iter_mut().zip(&mut points) {
            *slot = point;
        }
        data.extend(points);
        data.capacity() != capacity
    };
    stream.position.set(end);
    if grew {
        super::sync_payload::<StringIo>(rt, this)?;
    }
    Ok(())
}
fn text_seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let offset = seek_integer(rt, args[0])?;
    let whence = if args.len() > 1 {
        whence_integer(rt, args[1])?
    } else {
        0
    };
    text_live(rt, this)?;
    if !(0..=2).contains(&whence) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("Invalid whence ({whence}, should be 0, 1 or 2)"),
        ));
    }
    if whence != 0 && offset != 0 {
        return Err(rt.raise(Exc::OSError, "Can't do nonzero cur-relative seeks"));
    }
    if offset < 0 {
        return Err(rt.raise(Exc::ValueError, format!("Negative seek position {offset}")));
    }
    let stream = text(&this);
    let position = match whence {
        1 => stream.position.get(),
        2 => stream.data.borrow().len(),
        _ => offset as usize,
    };
    stream.position.set(position);
    int::from_i64(rt, position as i64)
}
/// `StringIO.truncate(pos=None, /)`: the stream is checked before `pos` converts like
/// `PyLong_AsLong` (3.15).
fn text_truncate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let value = optional(args);
    text_live(rt, this)?;
    let length = if value.is_missing() || value.is_none() {
        text(&this).position.get() as i64
    } else {
        let index = objects::number::index(rt, value)?;
        let Some(length) = int::to_i64(index) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            ));
        };
        if length < 0 {
            return Err(rt.raise(Exc::ValueError, format!("negative pos value {length}")));
        }
        length
    };
    text(&this).data.borrow_mut().truncate(length as usize);
    int::from_i64(rt, length)
}
fn text_newlines(rt: &mut Rt, this: Value) -> PyResult<Value> {
    text_live(rt, this)?;
    let seen = text(&this).seen.get();
    let mut values = [Value::NONE; 3];
    let mut length = 0;
    for (mask, newline) in [(1, "\r"), (2, "\n"), (4, "\r\n")] {
        if seen & mask != 0 {
            values[length] = string::from_str(rt, newline)?;
            length += 1;
        }
    }
    match length {
        0 => Ok(Value::NONE),
        1 => Ok(values[0]),
        _ => tuple::from_slice(rt, &values[..length]),
    }
}
fn newline_value(rt: &mut Rt, newline: Newline) -> PyResult<Value> {
    match newline {
        Newline::Universal => Ok(Value::NONE),
        Newline::Preserve => string::from_str(rt, ""),
        Newline::Lf => string::from_str(rt, "\n"),
        Newline::Cr => string::from_str(rt, "\r"),
        Newline::CrLf => string::from_str(rt, "\r\n"),
    }
}
fn text_getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = text_value(rt, this)?;
    let newline = newline_value(rt, text(&this).newline.get())?;
    let position = text_tell(rt, this)?;
    let namespace = state_dict(rt, this)?;
    tuple::from_slice(rt, &[value, newline, position, namespace])
}
fn text_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    if text(&this).initialized.get() && text(&this).closed.get() {
        text_live(rt, this)?;
    }
    let state = state_tuple(rt, state, "StringIO", 4)?;
    let initial = tuple::item(state, 0);
    let newline = tuple::item(state, 1);
    text_init(rt, this, &[initial, newline], Value::NONE)?;
    super::sync_payload::<StringIo>(rt, this)?;
    // Pickle state contains already translated text. Restore it without a second
    // translation; initialization above still reconstructs universal-newline history.
    let data = if initial.is_none() {
        Vec::new()
    } else {
        points(rt, initial, true)?
    };
    *text(&this).data.borrow_mut() = data;
    super::sync_payload::<StringIo>(rt, this)?;
    let position = state_position(rt, tuple::item(state, 2), "third")?;
    text(&this).position.set(position);
    restore_dict(rt, this, tuple::item(state, 3), "fourth")?;
    Ok(Value::NONE)
}

static BYTES_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(bytes_new)),
    MethodDef::method("__init__", io_keywords!(BytesIo, bytes_init)),
    MethodDef::getter("closed", bytes_closed),
    MethodDef::method("close", io_noargs!(BytesIo, bytes_close)),
    MethodDef::method("flush", io_noargs!(BytesIo, bytes_flush)),
    MethodDef::method("isatty", io_noargs!(BytesIo, bytes_isatty)),
    MethodDef::method("readable", io_noargs!(BytesIo, bytes_capability)),
    MethodDef::method("writable", io_noargs!(BytesIo, bytes_capability)),
    MethodDef::method("seekable", io_noargs!(BytesIo, bytes_capability)),
    MethodDef::method("tell", io_noargs!(BytesIo, bytes_tell)),
    MethodDef::method("getvalue", io_noargs!(BytesIo, bytes_value)),
    MethodDef::method("getbuffer", io_noargs!(BytesIo, bytes_getbuffer)),
    MethodDef::method("read", io_positional!(BytesIo, 0, 1, bytes_read)),
    MethodDef::method("read1", io_positional!(BytesIo, 0, 1, bytes_read)),
    MethodDef::method("readline", io_positional!(BytesIo, 0, 1, bytes_readline)),
    MethodDef::method("readlines", io_positional!(BytesIo, 0, 1, bytes_readlines)),
    MethodDef::method("__next__", io_noargs!(BytesIo, bytes_next)),
    MethodDef::method("readinto", io_onearg!(BytesIo, bytes_readinto)),
    MethodDef::method("readinto1", io_onearg!(BytesIo, bytes_readinto)),
    MethodDef::method("write", io_onearg!(BytesIo, bytes_write)),
    MethodDef::method("seek", io_positional!(BytesIo, 1, 2, bytes_seek)),
    MethodDef::method("truncate", io_positional!(BytesIo, 0, 1, bytes_truncate)),
    MethodDef::method("__getstate__", io_noargs!(BytesIo, bytes_getstate)),
    MethodDef::method("__setstate__", io_onearg!(BytesIo, bytes_setstate)),
    MethodDef::method("__sizeof__", io_noargs!(BytesIo, bytes_sizeof)),
];
static TEXT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(text_new)),
    MethodDef::method("__init__", io_keywords!(StringIo, text_init)),
    MethodDef::getter("closed", io_get!(StringIo, text_closed)),
    MethodDef::getter("newlines", io_get!(StringIo, text_newlines)),
    MethodDef::getter("line_buffering", io_get!(StringIo, text_line_buffering)),
    MethodDef::method("close", io_noargs!(StringIo, text_close)),
    MethodDef::method("flush", io_noargs!(StringIo, text_flush)),
    MethodDef::method("readable", io_noargs!(StringIo, text_capability)),
    MethodDef::method("writable", io_noargs!(StringIo, text_capability)),
    MethodDef::method("seekable", io_noargs!(StringIo, text_capability)),
    MethodDef::method("tell", io_noargs!(StringIo, text_tell)),
    MethodDef::method("getvalue", io_noargs!(StringIo, text_value)),
    MethodDef::method("__next__", io_noargs!(StringIo, text_next)),
    MethodDef::method("read", io_positional!(StringIo, 0, 1, text_read)),
    MethodDef::method("readline", io_positional!(StringIo, 0, 1, text_readline)),
    MethodDef::method("write", io_onearg!(StringIo, text_write)),
    MethodDef::method("seek", io_positional!(StringIo, 1, 2, text_seek)),
    MethodDef::method("truncate", io_positional!(StringIo, 0, 1, text_truncate)),
    MethodDef::method("__getstate__", io_noargs!(StringIo, text_getstate)),
    MethodDef::method("__setstate__", io_onearg!(StringIo, text_setstate)),
];
static BUFFER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(buffer_new)),
    MethodDef::method(
        "__buffer__",
        io_onearg!(BytesIoBuffer, buffer::dunder_buffer),
    ),
    MethodDef::method(
        "__release_buffer__",
        io_onearg!(BytesIoBuffer, buffer::dunder_release_buffer),
    ),
];

/// Exposes the private buffer-owner type in an already-created `_io` module.
pub(super) fn populate(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let class = super::ty(&mut vm.rt, &BYTES_IO_BUFFER);
    let value = class.value(&vm.rt);
    crate::module::add(vm, module, "_BytesIOBuffer", value)
}

/// Registers memory stream types after the shared I/O bases have been installed.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&BYTES_IO).is_some()
        && vm.registered_type(&STRING_IO).is_some()
        && vm.registered_type(&BYTES_IO_BUFFER).is_some()
    {
        return Ok(());
    }
    let buffer = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_BytesIOBuffer",
            module: "_io",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: BUFFER_METHODS,
        },
        &[],
    )?;
    buffer.buffer.set(Some(&BUFFER_PROCS));
    vm.register_type(&BYTES_IO_BUFFER, buffer);
    for (key, name, base, methods, doc) in [
        (
            &BYTES_IO,
            "BytesIO",
            &super::BUFFERED_IO_BASE,
            BYTES_METHODS,
            "Buffered I/O implementation using an in-memory bytes buffer.",
        ),
        (
            &STRING_IO,
            "StringIO",
            &super::TEXT_IO_BASE,
            TEXT_METHODS,
            "Text I/O implementation using an in-memory buffer.",
        ),
    ] {
        let base = super::ty(&mut vm.rt, base);
        let class = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "_io",
                doc: Some(doc),
                layout: super::layout(),
                flags: TypeFlags::BASE_TYPE,
                methods,
            },
            &[base],
        )?;
        vm.register_type(key, class);
    }
    Ok(())
}
