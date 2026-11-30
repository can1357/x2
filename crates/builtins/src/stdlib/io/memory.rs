//! In-memory binary and Unicode streams, including independently pinned buffer exports.
//!
//! `BytesIO` shares immutable bytes until a write or buffer acquisition detaches them.
//! Export leases own the Rust backing storage independently of GC sweep order.
//! `StringIO` positions count Unicode code points, including lone surrogates; its newline
//! policy translates on writes and records universal-newline history immediately.

use core::cell::{Cell, RefCell};
use std::borrow::Cow;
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
/// `StringIO` text: Latin-1 code units until a wider code point is stored, then UCS-4.
enum Units {
    Narrow(Vec<u8>),
    Wide(Vec<u32>),
}
impl Units {
    const fn new() -> Self {
        Self::Narrow(Vec::new())
    }
    const fn len(&self) -> usize {
        match self {
            Self::Narrow(data) => data.len(),
            Self::Wide(data) => data.len(),
        }
    }
    const fn capacity_bytes(&self) -> usize {
        match self {
            Self::Narrow(data) => data.capacity(),
            Self::Wide(data) => data.capacity() * size_of::<u32>(),
        }
    }
    fn truncate(&mut self, length: usize) {
        match self {
            Self::Narrow(data) => data.truncate(length),
            Self::Wide(data) => data.truncate(length),
        }
    }
    /// The code units of `text`, Latin-1 storage copied as it is.
    fn from_text(rt: &mut Rt, text: Gc<string::Str>) -> PyResult<Self> {
        if let Some(units) = string::narrow_units(&text) {
            let mut data = Vec::new();
            reserve(rt, &mut data, units.len())?;
            data.extend_from_slice(units);
            return Ok(Self::Narrow(data));
        }
        let mut data = Vec::new();
        reserve(rt, &mut data, string::len(text))?;
        data.extend(string::code_points(text));
        Ok(Self::Wide(data))
    }
    /// The code points of `points`, narrowed when every one is below U+0100.
    fn from_points(rt: &mut Rt, points: Vec<u32>) -> PyResult<Self> {
        if points.iter().any(|&point| point > 0xFF) {
            return Ok(Self::Wide(points));
        }
        let mut data = Vec::new();
        reserve(rt, &mut data, points.len())?;
        data.extend(points.iter().map(|&point| point as u8));
        Ok(Self::Narrow(data))
    }
    /// The UCS-4 storage, widening Latin-1 units first with room for `extra` more.
    fn wide(&mut self, rt: &mut Rt, extra: usize) -> PyResult<&mut Vec<u32>> {
        if let Self::Narrow(units) = self {
            let length = units
                .len()
                .checked_add(extra)
                .ok_or_else(|| rt.raise(Exc::OverflowError, "new position too large"))?;
            let mut data = Vec::new();
            reserve(rt, &mut data, length)?;
            data.extend(units.iter().map(|&unit| u32::from(unit)));
            *self = Self::Wide(data);
        }
        match self {
            Self::Wide(data) => Ok(data),
            Self::Narrow(_) => unreachable!("widened above"),
        }
    }
    /// The exact `str` of units `start..end`.
    fn text(&self, rt: &mut Rt, start: usize, end: usize) -> PyResult<Value> {
        match self {
            Self::Narrow(data) => string::from_latin1(rt, &data[start..end]),
            Self::Wide(data) => string::from_code_points(rt, &data[start..end]),
        }
    }
}
/// A `StringIO` storage unit, searched for line endings.
trait Unit: Copy + Into<u32> {
    fn find(span: &[Self], target: u8) -> Option<usize>;
    fn find_either(span: &[Self], a: u8, b: u8) -> Option<usize>;
}
impl Unit for u8 {
    fn find(span: &[Self], target: u8) -> Option<usize> {
        super::text::find_unit(span, target)
    }
    fn find_either(span: &[Self], a: u8, b: u8) -> Option<usize> {
        super::text::find_either_unit(span, a, b)
    }
}
impl Unit for u32 {
    fn find(span: &[Self], target: u8) -> Option<usize> {
        span.iter().position(|&point| point == Self::from(target))
    }
    fn find_either(span: &[Self], a: u8, b: u8) -> Option<usize> {
        span.iter()
            .position(|&point| point == Self::from(a) || point == Self::from(b))
    }
}
struct StringIo {
    data: RefCell<Units>,
    position: Cell<usize>,
    newline: Cell<Newline>,
    seen: Cell<u8>,
    closed: Cell<bool>,
    initialized: Cell<bool>,
}
// SAFETY: code points and scalar cells contain no Python edges.
unsafe impl native::NativeObject for StringIo {
    fn external_bytes(&self) -> usize {
        self.data.borrow().capacity_bytes()
    }
}

fn binary(this: &Value) -> &BytesIo {
    native::get(this).expect("BytesIO descriptor receiver")
}
/// The payload of a `BytesIO` method's receiver, checked once per call by the hot methods
/// that bypass the `io_*` wrappers (which validate and resynchronise on every call).
fn receiver<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a BytesIo> {
    native::get::<BytesIo>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("invalid native payload for '{}'", rt.type_name(*this)),
        )
    })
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
    // SAFETY: no certificate is claimed.
    unsafe { unexported_from_frame(rt, this, false) }
}
/// [`unexported`] in a method certified as called directly from a bytecode call window
/// (`from_frame`): obsolete native stack words do not keep views alive
/// ([`objects::buffer::ExportCounter::held_from_frame`]).
///
/// # Safety
/// When `from_frame` is true, the calling body holds no heap value but its rooted receiver
/// and arguments.
unsafe fn unexported_from_frame(rt: &mut Rt, this: Value, from_frame: bool) -> PyResult<()> {
    // SAFETY: caller contract.
    if unsafe { binary(&this).storage.exports.held_from_frame(rt, from_frame) } != 0 {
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
#[inline]
fn count(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if value.is_int() {
        Ok(value.as_int() as isize)
    } else if value.is_missing() || value.is_none() {
        Ok(-1)
    } else {
        count_object(rt, value)
    }
}
fn count_object(rt: &mut Rt, value: Value) -> PyResult<isize> {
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

fn binary_span(stream: &BytesIo) -> (*const u8, usize) {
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
        let (pointer, length) = binary_span(binary(&this));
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
    if value.is_int() {
        return Ok(value.as_int());
    }
    let index = objects::number::index(rt, value)?;
    int::to_i64(index).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })
}
fn whence_integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    if value.is_int() && i32::try_from(value.as_int()).is_ok() {
        return Ok(value.as_int());
    }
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
    // Empty in the vector form: a payload without references needs no rooting while
    // `native::alloc` allocates. `__init__` installs the initial value.
    let stream = native::alloc(
        rt,
        class,
        BytesIo {
            storage: Rc::new(ByteStorage {
                data: RefCell::new(Vec::new()),
                exports: Rc::new(ExportCounter::new()),
            }),
            snapshot: ValueCell::new(Value::MISSING),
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
/// Creates a writable BytesIO export without first allocating an immutable snapshot.
pub(crate) fn export_binary_buffer(rt: &mut Rt, input: Cow<'_, [u8]>) -> PyResult<Value> {
    let class = super::ty(rt, &BYTES_IO).value(rt);
    let stream = bytes_new(rt, class, &[], Value::NONE)?;
    let len = input.len();
    let data = match input {
        Cow::Owned(data) => data,
        Cow::Borrowed(input) => {
            let mut data = Vec::new();
            reserve(rt, &mut data, len)?;
            data.extend_from_slice(input);
            data
        }
    };
    let payload = binary(&stream);
    *payload.storage.data.borrow_mut() = data;
    payload.position.set(len);
    payload.allocated.set(len);
    super::sync_payload::<BytesIo>(rt, stream)?;
    bytes_getbuffer(rt, stream)
}
fn bytes_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [initial] = super::bind(rt, "BytesIO", args, names, ["initial_bytes"], 0, 1)?;
    unexported(rt, this)?;
    // Clear first: CPython leaves an empty, open stream when conversion fails.
    let given = !initial.is_missing() && !initial.is_none();
    let shared = given && rt.is_exact(initial, BuiltinType::Bytes);
    drop(binary(&this).storage.data.take());
    binary(&this).snapshot.set(
        rt,
        Gc::<native::Native>::downcast(this).expect("BytesIO object"),
        if shared {
            initial
        } else {
            rt.shared().consts.empty_bytes
        },
    );
    binary(&this).allocated.set(0);
    binary(&this).closed.set(false);
    super::mark_open(rt, this);
    binary(&this).position.set(0);
    if given && !shared {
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

/// Reads a known BytesIO payload without looking up its type or invoking Python.
pub(super) fn bytes_closed_direct(this: Value) -> Option<bool> {
    Some(native::get::<BytesIo>(&this)?.closed.get())
}
fn bytes_close(rt: &mut Rt, this: Value, from_frame: bool) -> PyResult<Value> {
    // SAFETY: this body holds only its receiver; the certificate is the dispatch's.
    unsafe { unexported_from_frame(rt, this, from_frame) }?;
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
    let (pointer, length) = binary_span(binary(&this));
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
/// The bytes from the position on, at most `limit` of them (all for a negative `limit`) and
/// through the first newline for `line`, the position moved past them; `None` at the end.
///
/// Reading everything from position 0 returns the shared value (`getvalue()`), as CPython
/// does; anything else is one exact bytes object copied straight from the backing store.
fn bytes_take(
    rt: &mut Rt,
    this: Value,
    stream: &BytesIo,
    limit: isize,
    line: bool,
) -> PyResult<Option<Value>> {
    if stream.closed.get() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on closed file."));
    }
    let (pointer, size) = binary_span(stream);
    // SAFETY: the rooted stream's snapshot or vector stays unchanged until the copy below:
    // bytes construction only allocates, and never reenters this stream.
    let data = unsafe { core::slice::from_raw_parts(pointer, size) };
    let start = stream.position.get().min(size);
    let rest = &data[start..];
    let mut length = usize::try_from(limit).map_or(rest.len(), |limit| limit.min(rest.len()));
    if line && let Some(index) = memchr::memchr(b'\n', &rest[..length]) {
        length = index + 1;
    }
    if length == 0 {
        return Ok(None);
    }
    let result = if length == size {
        let value = bytes_value(rt, this)?;
        super::sync_payload::<BytesIo>(rt, this)?;
        value
    } else {
        bytes::from_bytes(rt, &rest[..length])?
    };
    stream.position.set(start + length);
    Ok(Some(result))
}
/// `BytesIO.read(size)` and `read1(size)`: the size is converted before the closed check, as
/// CPython's argument clinic does.
fn bytes_read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let stream = receiver(rt, &this)?;
    let limit = count(rt, optional(args))?;
    let data = bytes_take(rt, this, stream, limit, false)?;
    Ok(data.unwrap_or_else(|| rt.shared().consts.empty_bytes))
}
/// `BytesIO.readline(size)`.
fn bytes_readline(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let stream = receiver(rt, &this)?;
    let limit = count(rt, optional(args))?;
    let data = bytes_take(rt, this, stream, limit, true)?;
    Ok(data.unwrap_or_else(|| rt.shared().consts.empty_bytes))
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
    while let Some(line) = bytes_take(rt, this, binary(&this), -1, true)? {
        let length = bytes::len(line).unwrap_or(0);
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
    let stream = receiver(rt, &this)?;
    bytes_take(rt, this, stream, -1, true)?
        .ok_or_else(|| rt.raise(Exc::StopIteration, ErrArg::Empty))
}
/// Copies the next bytes into `out`, advancing only on a nonempty read.
///
/// # Safety
/// `out` must be valid for `limit` byte writes. An export of this same stream may overlap.
unsafe fn copy_readinto(stream: &BytesIo, out: *mut u8, limit: usize) -> usize {
    let (pointer, size) = binary_span(stream);
    let start = stream.position.get().min(size);
    let length = limit.min(size - start);
    if length != 0 {
        // SAFETY: the backing span is live for the copy, and the caller provides the output.
        unsafe { core::ptr::copy(pointer.add(start), out, length) };
        stream.position.set(start + length);
    }
    length
}

/// An unshadowed exact BytesIO's `readinto` into the buffered reader's private window
/// or fresh result bytes. Declines closed streams for the normal error path.
pub(super) fn bytes_readinto_direct(
    rt: &Rt,
    raw: Value,
    out: &mut [core::mem::MaybeUninit<u8>],
) -> Option<usize> {
    if rt.thread().pending_poll() != 0 || attrs::existing_dict(rt, raw).is_some() {
        return None;
    }
    let stream = native::get::<BytesIo>(&raw)?;
    if stream.closed.get() {
        return None;
    }
    // SAFETY: the buffered layer supplies this many exclusively writable bytes.
    Some(unsafe { copy_readinto(stream, out.as_mut_ptr().cast(), out.len()) })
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
        // SAFETY: the acquired writable view stays live through the copy.
        Some(unsafe { copy_readinto(binary(&this), output.as_mut_ptr(), output.len()) })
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
/// `BytesIO.write(b)`: exact bytes and bytearrays are copied straight from their payload; any
/// other source (or a stream with live views, which may be unreachable ones to collect first)
/// is pinned through the buffer protocol for the copy.
fn bytes_write(rt: &mut Rt, this: Value, source: Value, from_frame: bool) -> PyResult<Value> {
    let stream = receiver(rt, &this)?;
    let shared =
        Gc::<bytes::Bytes>::downcast(source).filter(|_| rt.is_exact(source, BuiltinType::Bytes));
    let array = Gc::<bytes::ByteArray>::downcast(source)
        .filter(|_| rt.is_exact(source, BuiltinType::ByteArray));
    let (pointer, length) = match (shared, array) {
        (Some(data), _) if stream.storage.exports.active() == 0 => (
            bytes::as_bytes(&data).as_ptr(),
            bytes::as_bytes(&data).len(),
        ),
        (None, Some(array)) if stream.storage.exports.active() == 0 => (
            bytes::array_data_ptr(array).cast_const(),
            bytes::len(source).unwrap_or(0),
        ),
        _ => {
            let result = bytes_write_export(rt, this, source, from_frame);
            super::sync_payload::<BytesIo>(rt, this)?;
            return result;
        }
    };
    let input = if length == 0 {
        &[]
    } else {
        // SAFETY: the rooted argument's live window holds `length` initialised bytes, and
        // nothing below runs Python or allocates through the runtime until the copy is done.
        unsafe { core::slice::from_raw_parts(pointer, length) }
    };
    if shared.is_some()
        && length > 1
        && !stream.closed.get()
        && stream.position.get() == 0
        && stream.allocated.get() == 0
        && binary_span(stream).1 == 0
    {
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
    // Nothing below allocates or runs Python, so the payload stays put; the owned-memory
    // charge changes only with the vector's capacity.
    let capacity = stream.storage.data.borrow().capacity();
    let result = bytes_write_span::<false>(stream, input);
    if stream.storage.data.borrow().capacity() != capacity {
        super::sync_payload::<BytesIo>(rt, this)?;
    }
    if let Err(error) = result {
        return Err(write_error(rt, error));
    }
    int::from_i64(rt, length as i64)
}
/// Whether an exact BytesIO can accept a raw native slice without exporting or collecting.
pub(super) fn bytes_direct_writable(this: Value) -> bool {
    native::get::<BytesIo>(&this)
        .is_some_and(|s| !s.closed.get() && s.storage.exports.active() == 0)
}

/// Writes an independent slice after `bytes_direct_writable` has preflighted the stream.
pub(super) fn bytes_write_direct(rt: &mut Rt, this: Value, data: &[u8]) -> PyResult<()> {
    let stream = binary(&this);
    let capacity = stream.storage.data.borrow().capacity();
    let result = bytes_write_span::<false>(stream, data);
    if stream.storage.data.borrow().capacity() != capacity {
        super::sync_payload::<BytesIo>(rt, this)?;
    }
    result.map_err(|error| write_error(rt, error))
}

fn write_error(rt: &mut Rt, (exception, message): (Exc, &'static str)) -> objects::Raised {
    if message.is_empty() {
        rt.raise(exception, ErrArg::Empty)
    } else {
        rt.raise(exception, message)
    }
}
fn bytes_write_export(
    rt: &mut Rt,
    this: Value,
    source: Value,
    from_frame: bool,
) -> PyResult<Value> {
    // Reclaim unreachable views before acquiring the source, which can run Python and
    // may itself pin this stream (ADR 0120). No data pointer is live yet.
    // SAFETY: this body holds only its receiver and argument, both rooted by the call
    // window when the dispatch certified it.
    unsafe { binary(&this).storage.exports.held_from_frame(rt, from_frame) };
    buffer::with_contiguous_export(rt, source, |rt, span| {
        // SAFETY: `span` is pinned for this call; no Python runs while copying its bytes.
        let input = unsafe { &*span };
        let length = input.len();
        let result = bytes_write_span::<true>(binary(&this), input);
        // Charge growth before exporting code's release callback can run.
        super::sync_payload::<BytesIo>(rt, this)?;
        if let Err(error) = result {
            return Err(write_error(rt, error));
        }
        int::from_i64(rt, length as i64)
    })
}

fn bytes_write_span<const CHECK_EXPORTS: bool>(
    stream: &BytesIo,
    input: &[u8],
) -> Result<(), (Exc, &'static str)> {
    let length = input.len();
    // Keep the export alive until the copy is complete. In particular, a source
    // exporting this very stream must prohibit a write even when it is empty.
    if stream.closed.get() {
        Err((Exc::ValueError, "I/O operation on closed file."))
    } else if CHECK_EXPORTS && stream.storage.exports.active() != 0 {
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
            let (pointer, size) = binary_span(stream);
            let mut output = stream.storage.data.borrow_mut();
            let required = end.max(size);
            let used = output.len();
            if required > output.capacity() && output.try_reserve(required - used).is_err() {
                Err((Exc::MemoryError, ""))
            } else {
                if !stream.snapshot.get().is_missing() {
                    // SAFETY: this rooted immutable snapshot is disjoint from the
                    // vector; no Python or GC allocation occurs while copying it.
                    output.extend_from_slice(unsafe { core::slice::from_raw_parts(pointer, size) });
                    stream.snapshot.set_immediate(Value::MISSING);
                    // A first write's snapshot already counts CPython's `size + 1` buffer.
                    stream.allocated.set(stream.allocated.get().max(size));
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
                // A gap past the end reads as zero bytes; the rest is appended, never
                // zero-filled first.
                if position > output.len() {
                    output.resize(position, 0);
                }
                let initialised = output.len();
                // SAFETY: the vector holds `end` bytes of capacity (reserved above) and is
                // initialised up to at least `position`; the bytes written past its length
                // are initialised before it is extended to them. The source is a separate
                // object (a pinned export or immutable bytes), never this vector.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        input.as_ptr(),
                        output.as_mut_ptr().add(position),
                        length,
                    );
                    output.set_len(end.max(initialised));
                }
                stream.position.set(end);
                Ok(())
            }
        }
    } else {
        Err((Exc::OverflowError, "new position too large"))
    }
}
/// `BytesIO.seek(pos, whence=0)`; it never changes the owned memory.
fn bytes_seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let stream = receiver(rt, &this)?;
    let offset = seek_integer(rt, args[0])?;
    let whence = if args.len() > 1 {
        whence_integer(rt, args[1])?
    } else {
        0
    };
    if stream.closed.get() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on closed file."));
    }
    let base = match whence {
        0 => {
            if offset < 0 {
                return Err(rt.raise(Exc::ValueError, format!("negative seek value {offset}")));
            }
            0
        }
        1 => stream.position.get(),
        2 => binary_span(stream).1,
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                format!("invalid whence ({whence}, should be 0, 1 or 2)"),
            ));
        }
    };
    // `base` is at most `isize::MAX`, so only a positive offset can overflow.
    let Some(position) = (base as i64)
        .checked_add(offset)
        .map(|position| position.max(0))
    else {
        return Err(rt.raise(Exc::OverflowError, "new position too large"));
    };
    stream.position.set(position as usize);
    int::from_i64(rt, position)
}
fn bytes_truncate(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    binary_live(rt, this)?;
    // SAFETY: this body holds only its receiver and arguments; the certificate is the
    // dispatch's.
    unsafe { unexported_from_frame(rt, this, from_frame) }?;
    let value = optional(args);
    let length = if value.is_missing() || value.is_none() {
        binary(&this).position.get() as i64
    } else {
        super::integer(rt, value)?
    };
    binary_live(rt, this)?;
    // SAFETY: as above, past the conversion of the size to a Rust integer.
    unsafe { unexported_from_frame(rt, this, from_frame) }?;
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, format!("negative size value {length}")));
    }
    if (length as usize) < binary_span(binary(&this)).1 {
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
static BUFFER_PROCS: BufferProcs = BufferProcs::new(export_bytes);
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
            data: RefCell::new(Units::new()),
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
    match string::narrow_units(&value) {
        Some(units) => result.extend(units.iter().map(|&unit| u32::from(unit))),
        None => result.extend(string::code_points(value)),
    }
    Ok(result)
}
/// The end of the line starting at `start` in `data[..end]`: just past its line ending,
/// or `end`.
fn text_line_end<T: Unit>(data: &[T], start: usize, end: usize, newline: Newline) -> usize {
    let span = &data[start..end];
    let unit = |at: usize| -> Option<u32> { span.get(at).map(|&unit| unit.into()) };
    let found = match newline {
        Newline::Lf | Newline::Universal => T::find(span, b'\n'),
        Newline::Cr => T::find(span, b'\r'),
        Newline::CrLf => {
            let mut from = 0;
            loop {
                let Some(at) = T::find(&span[from..], b'\r') else {
                    break None;
                };
                let at = from + at;
                if unit(at + 1) == Some(10) {
                    break Some(at + 1);
                }
                from = at + 1;
            }
        }
        Newline::Preserve => T::find_either(span, b'\n', b'\r').map(|at| {
            if unit(at) == Some(13) && unit(at + 1) == Some(10) {
                at + 1
            } else {
                at
            }
        }),
    };
    found.map_or(end, |at| start + at + 1)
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
    let (data, seen) = if initial.is_missing() || initial.is_none() {
        (Units::new(), 0)
    } else if matches!(newline, Newline::Lf) {
        let initial = text_argument(rt, initial, true)?;
        (Units::from_text(rt, initial)?, 0)
    } else {
        let input = points(rt, initial, true)?;
        let (input, seen) = translate(rt, input, newline)?;
        (Units::from_points(rt, input)?, seen)
    };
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
    *stream.data.borrow_mut() = Units::new();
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
    let data = text(&this).data.borrow();
    // String construction never runs Python, so the borrow cannot be contended.
    data.text(rt, 0, data.len())
}
fn text_read_common(rt: &mut Rt, this: Value, args: &[Value], line: bool) -> PyResult<Value> {
    let limit = count(rt, optional(args))?;
    text_live(rt, this)?;
    let stream = text(&this);
    let data = stream.data.borrow();
    let start = stream.position.get().min(data.len());
    let mut end = if limit < 0 {
        data.len()
    } else {
        start.saturating_add(limit as usize).min(data.len())
    };
    if line {
        let newline = stream.newline.get();
        end = match &*data {
            Units::Narrow(units) => text_line_end(units.as_slice(), start, end, newline),
            Units::Wide(points) => text_line_end(points.as_slice(), start, end, newline),
        };
    }
    // String construction never runs Python, so the borrow cannot be contended.
    let result = data.text(rt, start, end)?;
    if end != start {
        stream.position.set(end);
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
    if matches!(newline, Newline::Lf) && stream.position.get() == stream.data.borrow().len() {
        // Appending, the common case: one copy into reserved storage.
        let grew = {
            let mut data = stream.data.borrow_mut();
            let capacity = data.capacity_bytes();
            let end = data
                .len()
                .checked_add(length)
                .ok_or_else(|| rt.raise(Exc::OverflowError, "new position too large"))?;
            match (&mut *data, string::narrow_units(&input)) {
                (Units::Narrow(data), Some(units)) => {
                    reserve(rt, data, end)?;
                    data.extend_from_slice(units);
                }
                (Units::Wide(data), Some(units)) => {
                    reserve(rt, data, end)?;
                    data.extend(units.iter().map(|&unit| u32::from(unit)));
                }
                (data, None) => {
                    let data = data.wide(rt, length)?;
                    reserve(rt, data, end)?;
                    data.extend(string::code_points(input));
                }
            }
            stream.position.set(end);
            data.capacity_bytes() != capacity
        };
        if grew {
            super::sync_payload::<StringIo>(rt, this)?;
        }
    } else {
        let mut points = Vec::new();
        reserve(rt, &mut points, length)?;
        points.extend(string::code_points(input));
        let (output, seen) = translate(rt, points, newline)?;
        stream.seen.set(stream.seen.get() | seen);
        write_text_points(rt, this, stream, &output)?;
    }
    int::from_i64(rt, length as i64)
}

/// The payload of `this` when `print` may append its pieces as `text_write`'s appending path
/// does: an exact, live `StringIO` with `newline='\n'`, positioned at its end, and no
/// instance attribute shadowing `write` (the class is immutable).
fn print_sink<'a>(rt: &mut Rt, this: &'a Value) -> Option<&'a StringIo> {
    let stream = native::get::<StringIo>(this)?;
    if rt.type_of(*this) != super::ty(rt, &STRING_IO)
        || !stream.initialized.get()
        || stream.closed.get()
        || !matches!(stream.newline.get(), Newline::Lf)
        || stream.position.get() != stream.data.borrow().len()
    {
        return None;
    }
    let field = super::layout().dict_field as u32;
    if let Some(dict) = Gc::<dict::Dict>::downcast(objects::instance::field(rt, *this, field)) {
        let key = objects::intern::intern_static(rt, "write")
            .ok()
            .and_then(Gc::<string::Str>::downcast)?;
        if dict::get_str(dict, key).is_some() {
            return None;
        }
    }
    Some(stream)
}

/// Whether [`string_io_print`] would append `pieces` to `this` now (nothing written).
pub(crate) fn string_io_print_fits(
    rt: &mut Rt,
    this: Value,
    pieces: &crate::io::PrintPieces<'_>,
) -> bool {
    print_sink(rt, &this).is_some_and(|stream| {
        stream
            .position
            .get()
            .checked_add(pieces.bound())
            .is_some_and(|end| end <= isize::MAX as usize / size_of::<u32>())
    })
}

/// Appends the pieces of one `print` call to an exact `StringIO` ([`print_sink`]) as their
/// separate `write` calls would; `None`, with nothing written, for any other sink or state.
pub(crate) fn string_io_print(
    rt: &mut Rt,
    this: Value,
    pieces: &crate::io::PrintPieces<'_>,
) -> Option<PyResult<Value>> {
    let stream = print_sink(rt, &this)?;
    let grew = {
        let mut data = stream.data.borrow_mut();
        let capacity = data.capacity_bytes();
        // The bound over-counts formatted numbers: a position the exact pieces might not
        // reach leaves the error, if any, to the separate writes.
        let end = data
            .len()
            .checked_add(pieces.bound())
            .filter(|&end| end <= isize::MAX as usize / size_of::<u32>())?;
        let reserved = match &mut *data {
            Units::Narrow(data) => reserve(rt, data, end),
            Units::Wide(data) => reserve(rt, data, end),
        };
        if let Err(raised) = reserved {
            return Some(Err(raised));
        }
        match &mut *data {
            Units::Narrow(data) => pieces.append_to(data),
            Units::Wide(data) => {
                pieces.emit(|piece| data.extend(piece.iter().map(|&unit| u32::from(unit))));
            }
        }
        stream.position.set(data.len());
        data.capacity_bytes() != capacity
    };
    if grew && let Err(raised) = super::sync_payload::<StringIo>(rt, this) {
        return Some(Err(raised));
    }
    Some(Ok(Value::NONE))
}

/// Writes `points` at the stream position, padding a gap before it with NULs.
fn write_text_points(rt: &mut Rt, this: Value, stream: &StringIo, points: &[u32]) -> PyResult<()> {
    if points.is_empty() {
        return Ok(());
    }
    let position = stream.position.get();
    let end = position
        .checked_add(points.len())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "new position too large"))?;
    let grew = {
        let mut data = stream.data.borrow_mut();
        let capacity = data.capacity_bytes();
        if points.iter().any(|&point| point > 0xFF) {
            let extra = end.saturating_sub(data.len());
            data.wide(rt, extra)?;
        }
        match &mut *data {
            Units::Narrow(data) => {
                reserve(rt, data, end)?;
                if position > data.len() {
                    data.resize(position, 0);
                }
                let overwrite = end.min(data.len());
                let (old, new) = points.split_at(overwrite - position);
                for (slot, &point) in data[position..overwrite].iter_mut().zip(old) {
                    *slot = point as u8;
                }
                data.extend(new.iter().map(|&point| point as u8));
            }
            Units::Wide(data) => {
                reserve(rt, data, end)?;
                if position > data.len() {
                    data.resize(position, 0);
                }
                let overwrite = end.min(data.len());
                let (old, new) = points.split_at(overwrite - position);
                data[position..overwrite].copy_from_slice(old);
                data.extend_from_slice(new);
            }
        }
        data.capacity_bytes() != capacity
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
        Units::new()
    } else {
        let initial = text_argument(rt, initial, true)?;
        Units::from_text(rt, initial)?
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
    MethodDef::method("close", io_noargs_frame!(BytesIo, bytes_close)),
    MethodDef::method("flush", io_noargs!(BytesIo, bytes_flush)),
    MethodDef::method("isatty", io_noargs!(BytesIo, bytes_isatty)),
    MethodDef::method("readable", io_noargs!(BytesIo, bytes_capability)),
    MethodDef::method("writable", io_noargs!(BytesIo, bytes_capability)),
    MethodDef::method("seekable", io_noargs!(BytesIo, bytes_capability)),
    MethodDef::method("tell", io_noargs!(BytesIo, bytes_tell)),
    MethodDef::method("getvalue", io_noargs!(BytesIo, bytes_value)),
    MethodDef::method("getbuffer", io_noargs!(BytesIo, bytes_getbuffer)),
    // The hot methods validate their receiver themselves and charge owned memory only when
    // it changes.
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: bytes_read,
        },
    ),
    MethodDef::method(
        "read1",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: bytes_read,
        },
    ),
    MethodDef::method(
        "readline",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: bytes_readline,
        },
    ),
    MethodDef::method("readlines", io_positional!(BytesIo, 0, 1, bytes_readlines)),
    MethodDef::method("__next__", NativeFn::NoArgs(bytes_next)),
    MethodDef::method("readinto", io_onearg!(BytesIo, bytes_readinto)),
    MethodDef::method("readinto1", io_onearg!(BytesIo, bytes_readinto)),
    MethodDef::method("write", NativeFn::OneArgWithFrameOrigin(bytes_write)),
    MethodDef::method(
        "seek",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: bytes_seek,
        },
    ),
    MethodDef::method("truncate", io_positional_frame!(BytesIo, 0, 1, bytes_truncate)),
    MethodDef::method("__getstate__", io_noargs!(BytesIo, bytes_getstate)),
    MethodDef::method("__setstate__", io_onearg!(BytesIo, bytes_setstate)),
    MethodDef::method("__sizeof__", io_noargs!(BytesIo, bytes_sizeof)),
];
/// Positional StringIO trace leaves. Refuse before size or offset conversion would
/// invoke an arbitrary `__index__`; a receiver without the payload uses the normal error path.
fn trace_text_positional(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    min: usize,
    max: usize,
    body: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> Option<PyResult<Value>> {
    if !names.is_none()
        || !(min..=max).contains(&args.len())
        || !args.iter().all(|arg| arg.is_int() || (min == 0 && arg.is_none()))
    {
        return None;
    }
    native::get::<StringIo>(&this)?;
    Some(body(rt, this, args))
}

fn trace_text_write(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[value] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    native::get::<StringIo>(&this)?;
    let result = text_write(rt, this, value);
    Some(super::sync_payload::<StringIo>(rt, this).and(result))
}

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
    MethodDef::method("read", io_positional!(StringIo, 0, 1, text_read)).with_trace(
        |rt, this, args, names| trace_text_positional(rt, this, args, names, 0, 1, text_read),
    ),
    MethodDef::method("readline", io_positional!(StringIo, 0, 1, text_readline)).with_trace(
        |rt, this, args, names| trace_text_positional(rt, this, args, names, 0, 1, text_readline),
    ),
    MethodDef::method("write", io_onearg!(StringIo, text_write)).with_trace(trace_text_write),
    MethodDef::method("seek", io_positional!(StringIo, 1, 2, text_seek)).with_trace(
        |rt, this, args, names| trace_text_positional(rt, this, args, names, 1, 2, text_seek),
    ),
    MethodDef::method("truncate", io_positional!(StringIo, 0, 1, text_truncate)).with_trace(
        |rt, this, args, names| trace_text_positional(rt, this, args, names, 0, 1, text_truncate),
    ),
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
