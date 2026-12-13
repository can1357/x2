//! Buffered binary streams: one shared read/write window, with raw calls outside borrows.

use core::cell::{Cell, RefCell};
use core::hint::black_box;
use core::mem::{self, MaybeUninit};
use std::rc::Rc;
use std::time::{Duration, Instant};

use abi::Value;
use gc::Tracer;
use objects::buffer::{
    BufferAccess, BufferExport, BufferFlags, BufferProcs, ExportCounter, RawSliceMut,
};
use objects::{
    ErrArg, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, TypeFlags, ValueCell, attribute,
    buffer, bytes, call, container, int, native, number, repr, slice, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use crate::stdlib::release::{NativeGuard, NativeMutex};

use super::{
    BUFFERED_IO_BASE, bind, call_method, default, getattr, short_type_name, ty, unsupported,
};

/// Registry identity of `_io.BufferedReader`.
pub static BUFFERED_READER: TypeKey = TypeKey::new("_io.BufferedReader");
/// Registry identity of the private exporter that lends a stream's bytes to `raw.readinto`.
static BUFFERED_WINDOW: TypeKey = TypeKey::new("_io._BufferedWindow");
/// Registry identity of `_io.BufferedWriter`.
pub static BUFFERED_WRITER: TypeKey = TypeKey::new("_io.BufferedWriter");
/// Registry identity of `_io.BufferedRandom`.
pub static BUFFERED_RANDOM: TypeKey = TypeKey::new("_io.BufferedRandom");
/// Registry identity of `_io.BufferedRWPair`.
pub static BUFFERED_RW_PAIR: TypeKey = TypeKey::new("_io.BufferedRWPair");

// Explicit buffered constructors use this constant, not raw._blksize. The dynamic
// max(DEFAULT_BUFFER_SIZE, min(raw._blksize, 8 MiB)) policy belongs to open().
const DEFAULT_BUFFER_SIZE: usize = 131_072;

#[derive(Clone, Copy)]
enum Kind {
    Reader,
    Writer,
    Random,
}

impl Kind {
    const fn readable(self) -> bool {
        !matches!(self, Self::Writer)
    }

    const fn writable(self) -> bool {
        !matches!(self, Self::Reader)
    }
}

struct Buffered {
    kind: Kind,
    raw: ValueCell,
    initialized: Cell<bool>,
    detached: Cell<bool>,
    live: Cell<bool>,
    /// The raw stream is an exact `FileIO` (CPython's `fast_closed_checks`): its closed check
    /// runs no Python, so the window-only paths need none.
    raw_file: Cell<bool>,
    raw_bytes: Cell<bool>,
    /// CPython's `ENTER_BUFFERED` lock: held across raw calls, which may release the GIL.
    lock: NativeMutex,
    repr_busy: Cell<bool>,
    finalizing: Cell<bool>,
    standard_stream: Cell<bool>,
    capacity: Cell<usize>,
    buffer: RefCell<Vec<u8>>,
    pos: Cell<usize>,
    read_end: Cell<Option<usize>>,
    write_start: Cell<usize>,
    write_end: Cell<Option<usize>>,
    raw_pos: Cell<i64>,
    absolute: Cell<Option<i64>>,
    blocking_errno: Cell<i32>,
}

// SAFETY: raw is the only Python reference. The byte window contains no Values;
// neither tracing nor destruction calls Python or touches the raw object's storage.
unsafe impl native::NativeObject for Buffered {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.raw.get());
    }

    fn external_bytes(&self) -> usize {
        self.buffer.borrow().capacity()
    }
}

struct Pair {
    reader: ValueCell,
    writer: ValueCell,
}

// SAFETY: both Python edges are traced. Dropping ValueCells runs no Python.
unsafe impl native::NativeObject for Pair {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.reader.get());
        tracer.value(self.writer.get());
    }
}

fn state(this: &Value) -> &Buffered {
    native::get::<Buffered>(this).expect("buffered stream payload")
}

fn pair(this: &Value) -> &Pair {
    native::get::<Pair>(this).expect("BufferedRWPair payload")
}

/// Reports raw/buffer ownership edges without invoking subclass properties.
pub(super) fn shutdown_children(this: Value) -> Option<[Value; 2]> {
    if let Some(stream) = native::get::<Buffered>(&this) {
        Some([stream.raw.get(), Value::NONE])
    } else {
        native::get::<Pair>(&this).map(|pair| [pair.reader.get(), pair.writer.get()])
    }
}

/// Prepares an ordinary buffered stream for warning and cascading close.
pub(super) fn prepare_finalizer(this: Value) -> bool {
    let Some(stream) = native::get::<Buffered>(&this) else {
        return false;
    };
    if stream.standard_stream.get() {
        return false;
    }
    stream.finalizing.set(true);
    true
}

/// Exempts a canonical standard buffer from queue-driven close and warnings.
pub(super) fn mark_standard(this: Value) -> bool {
    let Some(stream) = native::get::<Buffered>(&this) else {
        return false;
    };
    stream.standard_stream.set(true);
    true
}

/// Tests the canonical standard-buffer flag without interpreting foreign payloads.
pub(super) fn is_standard(this: Value) -> bool {
    native::get::<Buffered>(&this).is_some_and(|stream| stream.standard_stream.get())
}

fn initialized(rt: &mut Rt, this: Value) -> PyResult<()> {
    if state(&this).initialized.get() {
        Ok(())
    } else {
        Err(rt.raise(
            Exc::ValueError,
            if state(&this).detached.get() {
                "raw stream has been detached"
            } else {
                "I/O operation on uninitialized object"
            },
        ))
    }
}

fn raw(rt: &mut Rt, this: Value) -> PyResult<Value> {
    initialized(rt, this)?;
    Ok(state(&this).raw.get())
}

fn ahead(this: Value) -> usize {
    let s = state(&this);
    s.read_end
        .get()
        .map_or(0, |end| end.saturating_sub(s.pos.get()))
}

fn raw_offset(this: Value) -> i64 {
    let s = state(&this);
    if (s.read_end.get().is_some() || s.write_end.get().is_some()) && s.raw_pos.get() >= 0 {
        s.raw_pos.get() - s.pos.get() as i64
    } else {
        0
    }
}

fn adjust_position(this: Value, pos: usize) {
    let s = state(&this);
    s.pos.set(pos);
    if let Some(end) = s.read_end.get() {
        s.read_end.set(Some(end.max(pos)));
    }
}

/// Takes the stream's lock like CPython's `ENTER_BUFFERED`: a call re-entering from the
/// thread that holds it raises `RuntimeError`, another thread waits with the GIL released.
/// While the interpreter finalizes, the wait lasts at most a second (a daemon thread that
/// stopped for good may hold the lock) before the process ends with a fatal error.
fn enter<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<NativeGuard<'a>> {
    let lock = &state(this).lock;
    if let Some(guard) = lock.try_lock(rt) {
        return Ok(guard);
    }
    if lock.held_here(rt) {
        let text = buffered_repr(rt, *this)?;
        let text = Gc::<string::Str>::downcast(text)
            .expect("repr is str")
            .to_string();
        return Err(rt.raise(Exc::RuntimeError, format!("reentrant call inside {text}")));
    }
    // SAFETY: `_io` entry points run only inside a VmThread, whose Rt is its first field.
    if !unsafe { VmThread::from_rt(rt) }.gil().finalizing() {
        return Ok(lock.lock(rt));
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    if let Some(guard) = lock.lock_until(rt, Some(deadline)) {
        return Ok(guard);
    }
    let text = match repr::ascii(rt, *this)
        .ok()
        .and_then(Gc::<string::Str>::downcast)
    {
        Some(text) => text.to_string(),
        None => String::from("<ascii(self) failed>"),
    };
    eprintln!(
        "Fatal Python error: _enter_buffered_busy: could not acquire lock for {text} at interpreter shutdown, possibly due to daemon threads\nPython runtime state: finalizing\n"
    );
    std::process::abort();
}

fn is_closed(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let s = state(&this);
    if !s.live.get() {
        return Ok(true);
    }
    if !s.initialized.get() {
        initialized(rt, this)?;
    }
    let raw = s.raw.get();
    // CPython's `fast_closed_checks`: an exact FileIO's `closed` is its descriptor.
    if s.raw_file.get() {
        return Ok(super::file::known_closed(raw));
    }
    let closed = raw_closed(rt, raw)?;
    number::truthy(rt, closed)
}

// The Vec is temporarily owned by this Rust frame, not borrowed from a payload.
// Recursive I/O is rejected before it can see the temporarily empty Vec. Position
// Cells stay published, so inquiries such as tell() remain valid inside raw calls.
fn locked<R>(
    rt: &mut Rt,
    this: Value,
    message: &'static str,
    allow_ahead: bool,
    body: impl FnOnce(&mut Rt, Value, &mut Vec<u8>) -> PyResult<R>,
) -> PyResult<R> {
    let _busy = lock_stream(rt, &this, message, allow_ahead)?;
    let s = state(&this);
    if s.buffer.borrow().is_empty() {
        let window = take_window(s.capacity.get())
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        *s.buffer.borrow_mut() = window;
        super::sync_payload::<Buffered>(rt, this)?;
    }
    let mut window = mem::take(&mut *s.buffer.borrow_mut());
    let result = body(rt, this, &mut window);
    *state(&this).buffer.borrow_mut() = window;
    result
}

fn lock_stream<'a>(
    rt: &mut Rt,
    this: &'a Value,
    message: &'static str,
    allow_ahead: bool,
) -> PyResult<NativeGuard<'a>> {
    initialized(rt, *this)?;
    let busy = enter(rt, this)?;
    if is_closed(rt, *this)? && (!allow_ahead || ahead(*this) == 0) {
        return Err(rt.raise(Exc::ValueError, message));
    }
    Ok(busy)
}

fn with_window<R>(
    rt: &mut Rt,
    this: Value,
    body: impl FnOnce(&mut Rt, Value, &mut Vec<u8>) -> PyResult<R>,
) -> PyResult<R> {
    let mut window = mem::take(&mut *state(&this).buffer.borrow_mut());
    let result = body(rt, this, &mut window);
    *state(&this).buffer.borrow_mut() = window;
    result
}

fn allocate(rt: &mut Rt, class: Value, kind: Kind) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    native::alloc(
        rt,
        class,
        Buffered {
            kind,
            raw: ValueCell::new(Value::NONE),
            initialized: Cell::new(false),
            detached: Cell::new(false),
            live: Cell::new(false),
            raw_file: Cell::new(false),
            raw_bytes: Cell::new(false),
            lock: NativeMutex::new(),
            repr_busy: Cell::new(false),
            finalizing: Cell::new(false),
            standard_stream: Cell::new(false),
            capacity: Cell::new(0),
            buffer: RefCell::new(Vec::new()),
            pos: Cell::new(0),
            read_end: Cell::new(None),
            write_start: Cell::new(0),
            write_end: Cell::new(None),
            raw_pos: Cell::new(-1),
            absolute: Cell::new(None),
            blocking_errno: Cell::new(0),
        },
    )
}

fn reader_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    allocate(rt, class, Kind::Reader)
}

fn writer_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    allocate(rt, class, Kind::Writer)
}

fn random_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    allocate(rt, class, Kind::Random)
}

fn capability(rt: &mut Rt, raw: Value, name: &'static str, message: &'static str) -> PyResult<()> {
    if call_method(rt, raw, name, &[])? != Value::TRUE {
        return Err(unsupported(rt, message));
    }
    Ok(())
}

fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = number::index(rt, value)?;
    int::to_i64(value).map(|n| n as isize).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })
}

fn buffer_size(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = default(
        value,
        Value::int(DEFAULT_BUFFER_SIZE as i64).expect("buffer default"),
    );
    ssize(rt, value)
}

fn offset(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let exact = number::index(rt, value)?;
    int::to_i64(exact).ok_or_else(|| {
        rt.raise(
            Exc::ValueError,
            format!(
                "cannot fit '{}' into an offset-sized integer",
                rt.type_name(value)
            ),
        )
    })
}

/// A zero-filled buffer of `capacity` (> 0) bytes from the allocator's zeroed path, so pages
/// the stream never reaches are never touched (a 128 KiB window per standard stream otherwise
/// costs resident memory in every interpreter); `None` when the allocation fails.
#[expect(
    clippy::same_length_and_capacity,
    reason = "the zeroed allocation is initialised over its whole capacity"
)]
fn zeroed_window(capacity: usize) -> Option<Vec<u8>> {
    let layout = std::alloc::Layout::array::<u8>(capacity).ok()?;
    // SAFETY: the layout has a non-zero size (the caller checked `capacity > 0`).
    let data = unsafe { std::alloc::alloc_zeroed(layout) };
    if data.is_null() {
        return None;
    }
    // SAFETY: `data` was allocated by the global allocator with the layout of `capacity` bytes,
    // all initialised to zero.
    Some(unsafe { Vec::from_raw_parts(data, capacity, capacity) })
}

/// Most windows a thread keeps from closed streams for reuse.
const SPARE_WINDOWS: usize = 2;

thread_local! {
    /// Windows of closed streams. A program that opens and closes streams in turn (a socket's
    /// `makefile` per request) reuses one instead of zeroing a fresh 128 KiB window each time.
    static SPARES: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

/// A window of `capacity` (> 0) bytes: a spare one of that size, else a zeroed allocation.
/// A spare window holds a closed stream's stale bytes, as CPython's reused `PyMem_Malloc`
/// buffers do; a stream only ever exposes bytes it has filled.
fn take_window(capacity: usize) -> Option<Vec<u8>> {
    let spare = SPARES.with_borrow_mut(|spares| {
        let index = spares.iter().position(|window| window.len() == capacity)?;
        Some(spares.swap_remove(index))
    });
    spare.or_else(|| zeroed_window(capacity))
}

/// Keeps a window a stream no longer uses for [`take_window`], unless enough are kept.
fn recycle_window(window: Vec<u8>) {
    if window.is_empty() {
        return;
    }
    SPARES.with_borrow_mut(|spares| {
        if spares.len() < SPARE_WINDOWS {
            spares.push(window);
        }
    });
}

fn initialize(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let constructor = match state(&this).kind {
        Kind::Reader => "BufferedReader",
        Kind::Writer => "BufferedWriter",
        Kind::Random => "BufferedRandom",
    };
    let [raw, capacity] = bind(rt, constructor, args, names, ["raw", "buffer_size"], 1, 2)?;
    let capacity = buffer_size(rt, capacity)?;
    let _busy = enter(rt, &this)?;
    state(&this).initialized.set(false);
    state(&this).detached.set(false);
    if matches!(state(&this).kind, Kind::Random) {
        capability(rt, raw, "seekable", "File or stream is not seekable.")?;
    }
    if state(&this).kind.readable() {
        capability(rt, raw, "readable", "File or stream is not readable.")?;
    }
    if state(&this).kind.writable() {
        capability(rt, raw, "writable", "File or stream is not writable.")?;
    }
    let owner = Gc::<native::Native>::downcast(this).expect("native owner");
    state(&this).raw.set(rt, owner, raw);
    // SAFETY: `_io` entry points run only inside a VmThread, whose Rt is its first field.
    let vm = unsafe { VmThread::from_rt(rt) };
    state(&this).raw_file.set(vm.is_registered_exact(raw, &super::FILE_IO));
    state(&this).raw_bytes.set(vm.is_registered_exact(raw, &super::BYTES_IO));
    if capacity <= 0 {
        return Err(rt.raise(Exc::ValueError, "buffer size must be strictly positive"));
    }
    let capacity = capacity as usize;
    // Default windows stay virtual until an operation actually needs buffered storage.
    // Preserve allocation-time failure for explicitly sized, potentially enormous windows.
    let window = if capacity == DEFAULT_BUFFER_SIZE {
        Vec::new()
    } else {
        take_window(capacity).ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?
    };
    state(&this).capacity.set(capacity);
    let previous = mem::replace(&mut *state(&this).buffer.borrow_mut(), window);
    recycle_window(previous);
    super::sync_payload::<Buffered>(rt, this)?;
    state(&this).pos.set(0);
    state(&this).read_end.set(None);
    state(&this).write_start.set(0);
    state(&this).write_end.set(None);
    state(&this).raw_pos.set(-1);
    state(&this).absolute.set(None);
    state(&this).live.set(true);
    if raw_tell(rt, this).is_err() {
        rt.clear_exception();
    }
    state(&this).initialized.set(true);
    // A stream `close` withdrew from finalization (`withdraw_closed`) is open again, and
    // so are the streams over it that withdrew while it was closed.
    let reopened = super::marked_closed(rt, this);
    super::mark_open(rt, this);
    if reopened {
        if rt.type_of(this).has_flags(TypeFlags::HAS_FINALIZER) {
            rt.register_finalizer(this);
        }
        super::reregister_streams_over(rt, this);
    }
    Ok(Value::NONE)
}

fn position(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let result = offset(rt, value)?;
    if result < 0 {
        return Err(rt.raise(
            Exc::OSError,
            format!("Raw stream returned invalid position {result}"),
        ));
    }
    Ok(result)
}

fn raw_tell(rt: &mut Rt, this: Value) -> PyResult<i64> {
    let raw = state(&this).raw.get();
    let result = call_method(rt, raw, "tell", &[])?;
    let result = position(rt, result)?;
    state(&this).absolute.set(Some(result));
    Ok(result)
}

fn raw_seek(rt: &mut Rt, this: Value, offset: i64, whence: i64) -> PyResult<i64> {
    let raw = raw(rt, this)?;
    let offset = int::from_i64(rt, offset)?;
    let whence = int::from_i64(rt, whence)?;
    let result = call_method(rt, raw, "seek", &[offset, whence])?;
    let result = position(rt, result)?;
    state(&this).absolute.set(Some(result));
    Ok(result)
}

fn advanced(this: Value, n: usize) {
    if let Some(pos) = state(&this).absolute.get() {
        state(&this).absolute.set(pos.checked_add(n as i64));
    }
}

fn interrupted(rt: &mut Rt) -> bool {
    if !rt.pending_matches(Exc::OSError) {
        return false;
    }
    let exception = rt.take_exception();
    let result = getattr(rt, exception, "errno");
    let interrupted = result.is_ok_and(|errno| int::to_i64(errno) == Some(i64::from(libc::EINTR)));
    rt.clear_exception();
    if !interrupted {
        let _ = rt.raise_value(exception);
    }
    interrupted
}

/// Runs pending signal handlers (`PyErr_CheckSignals`).
fn check_signals(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: every native I/O entry point belongs to a VmThread.
    unsafe { VmThread::from_rt(rt) }.service_poll()
}

fn raw_call(rt: &mut Rt, raw: Value, name: &'static str, view: Value) -> PyResult<Value> {
    loop {
        match call_method(rt, raw, name, &[view]) {
            Err(_) if interrupted(rt) => {}
            result => return result,
        }
    }
}

fn set_exception_attr(
    rt: &mut Rt,
    exception: Value,
    name: &'static str,
    value: Value,
) -> PyResult<()> {
    let name = string::from_str(rt, name)?;
    attribute::setattr(rt, exception, name, value)
}

fn length_result(
    rt: &mut Rt,
    result: Value,
    length: usize,
    reading: bool,
) -> PyResult<Option<usize>> {
    if result.is_none() {
        return Ok(None);
    }
    let n = match number::index_isize(rt, result, Some(Exc::ValueError)) {
        Ok(n) => n,
        Err(_) if reading => {
            let cause = rt.take_exception();
            let _ = rt.raise(Exc::OSError, "raw readinto() failed");
            let error = rt.take_exception();
            set_exception_attr(rt, error, "__cause__", cause)?;
            return Err(rt.raise_value(error));
        }
        Err(error) => return Err(error),
    };
    if n < 0 || n as usize > length {
        let name = if reading { "readinto" } else { "write" };
        return Err(rt.raise(
            Exc::OSError,
            format!(
                "raw {name}() returned invalid length {n} (should have been between 0 and {length})"
            ),
        ));
    }
    Ok(Some(n as usize))
}

fn raw_read_into(rt: &mut Rt, this: Value, view: Value, length: usize) -> PyResult<Option<usize>> {
    let raw = raw(rt, this)?;
    let result = raw_call(rt, raw, "readinto", view)?;
    let result = length_result(rt, result, length, true)?;
    counted(this, Ok(result))
}

/// Advances the stream's absolute position past the bytes a raw read reports.
fn counted(this: Value, result: PyResult<Option<usize>>) -> PyResult<Option<usize>> {
    let result = result?;
    if let Some(n) = result {
        advanced(this, n);
    }
    Ok(result)
}

/// The bytes a stream lends to `raw.readinto` through an anonymous memoryview, as CPython's
/// `_bufferedreader_raw_read` lends its buffer: raw writes straight into the window, with no
/// zeroed temporary to allocate and copy out of.
struct Lent {
    data: RefCell<Vec<u8>>,
    start: usize,
    length: usize,
    exports: Rc<ExportCounter>,
}

// SAFETY: no Python edges; destruction only frees the Rust vector.
unsafe impl native::NativeObject for Lent {
    fn trace(&self, _: &mut Tracer) {}
}

unsafe fn export_lent(rt: &mut Rt, this: Value, _: BufferFlags) -> PyResult<BufferExport> {
    super::validate_payload::<Lent>(rt, this)?;
    let lent = native::get::<Lent>(&this).expect("lent window payload");
    let pointer = lent.data.borrow_mut().as_mut_ptr().wrapping_add(lent.start);
    let lease = ExportCounter::acquire(&lent.exports);
    // SAFETY: `lend` sized the vector to cover `start + length` and neither resizes nor takes
    // it back while an export is live; the exporter owns it until then.
    Ok(unsafe { BufferExport::bytes(pointer, lent.length, BufferAccess::Writable, Some(lease)) })
}

static LENT_PROCS: BufferProcs = BufferProcs::new(export_lent);

fn lent_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "cannot create '_io._BufferedWindow' instances",
    ))
}

static LENT_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(lent_new))];

/// Reads straight into independent buffered-layer storage when the raw method is native.
fn direct_readinto(
    rt: &mut Rt,
    this: Value,
    raw: Value,
    out: &mut [MaybeUninit<u8>],
) -> Option<PyResult<Option<usize>>> {
    if state(&this).raw_bytes.get() {
        return super::memory::bytes_readinto_direct(rt, raw, out).map(|n| Ok(Some(n)));
    }
    super::file::exact_readinto_uninit(rt, raw, out)
}

/// `raw.readinto` into `data[start..start + length]`. The view is released afterwards; a
/// view raw kept alive past `release()` keeps the lent vector, and `data` gets a copy.
fn lend(
    rt: &mut Rt,
    this: Value,
    data: &mut Vec<u8>,
    start: usize,
    length: usize,
) -> PyResult<Option<usize>> {
    let raw_stream = raw(rt, this)?;
    let out = &mut data[start..start + length];
    // SAFETY: MaybeUninit<u8> has u8's layout; the raw read only writes initialized bytes.
    let out = unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast(), out.len()) };
    if let Some(result) = direct_readinto(rt, this, raw_stream, out) {
        return counted(this, result);
    }
    let class = ty(rt, &BUFFERED_WINDOW);
    let owner = native::alloc(
        rt,
        class,
        Lent {
            data: RefCell::new(Vec::new()),
            start,
            length,
            exports: Rc::new(ExportCounter::new()),
        },
    )?;
    let lent = native::get::<Lent>(&owner).expect("lent window payload");
    *lent.data.borrow_mut() = mem::take(data);
    let result = buffer::anonymous_memoryview(rt, owner).and_then(|view| {
        let result = raw_read_into(rt, this, view, length);
        let pending = if result.is_err() {
            rt.take_exception()
        } else {
            Value::NONE
        };
        if call_method(rt, view, "release", &[]).is_err() {
            rt.clear_exception();
        }
        if pending.is_none() {
            result
        } else {
            Err(rt.raise_value(pending))
        }
    });
    let lent = native::get::<Lent>(&owner).expect("lent window payload");
    *data = if lent.exports.active() == 0 {
        mem::take(&mut *lent.data.borrow_mut())
    } else {
        lent.data.borrow().clone()
    };
    result
}

fn read_block(rt: &mut Rt, this: Value, length: usize) -> PyResult<Option<Vec<u8>>> {
    let mut data = Vec::new();
    data.try_reserve_exact(length)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    data.resize(length, 0);
    let Some(n) = lend(rt, this, &mut data, 0, length)? else {
        return Ok(None);
    };
    data.truncate(n);
    Ok(Some(data))
}

/// A raw read of up to `out.len()` bytes straight into a result's payload, as CPython's
/// `_bufferedreader_raw_read` reads into the bytes it returns. A non-native raw gets a
/// lent block that is copied in (raw may keep its view).
fn read_raw_uninit(
    rt: &mut Rt,
    this: Value,
    out: &mut [MaybeUninit<u8>],
) -> PyResult<Option<usize>> {
    let raw_stream = raw(rt, this)?;
    if let Some(result) = direct_readinto(rt, this, raw_stream, out) {
        return counted(this, result);
    }
    let Some(data) = read_block(rt, this, out.len())? else {
        return Ok(None);
    };
    out[..data.len()].write_copy_of_slice(&data);
    Ok(Some(data.len()))
}

fn fill(rt: &mut Rt, this: Value, window: &mut Vec<u8>) -> PyResult<Option<usize>> {
    let start = state(&this).read_end.get().unwrap_or(0);
    let length = window.len() - start;
    let Some(n) = lend(rt, this, window, start, length)? else {
        return Ok(None);
    };
    state(&this).read_end.set(Some(start + n));
    state(&this).raw_pos.set((start + n) as i64);
    Ok(Some(n))
}

fn reset_errno() {
    // SAFETY: these C APIs return the current thread's writable errno location.
    #[cfg(target_vendor = "apple")]
    unsafe {
        *libc::__error() = 0;
    }
    // SAFETY: the Linux/Android errno location is thread-local writable storage.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "emscripten"))]
    unsafe {
        *libc::__errno_location() = 0;
    }
}

fn raw_write_view(rt: &mut Rt, this: Value, view: Value, length: usize) -> PyResult<Option<usize>> {
    let raw = raw(rt, this)?;
    let result = loop {
        reset_errno();
        let result = call_method(rt, raw, "write", &[view]);
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        match result {
            Err(_) if interrupted(rt) => {}
            Err(error) => return Err(error),
            Ok(result) => {
                state(&this).blocking_errno.set(errno);
                break result;
            }
        }
    };
    let result = length_result(rt, result, length, false)?;
    if let Some(n) = result {
        advanced(this, n);
    }
    Ok(result)
}

fn raw_write(rt: &mut Rt, this: Value, data: &[u8]) -> PyResult<Option<usize>> {
    // The raw object may retain its argument, so give it an independently owned
    // readonly snapshot rather than exposing the Rust window's allocation.
    let bytes = bytes::from_bytes(rt, data)?;
    let view = buffer::anonymous_memoryview(rt, bytes)?;
    raw_write_view(rt, this, view, data.len())
}

fn blocking(rt: &mut Rt, this: Value, written: usize) -> objects::Raised {
    let written = int::from_i64(rt, written as i64);
    let result = (|| {
        let written = written?;
        let message = string::from_str(rt, "write could not complete without blocking")?;
        let errno = int::from_i64(rt, i64::from(state(&this).blocking_errno.get()))?;
        let args = tuple::from_slice(rt, &[errno, message, written])?;
        Ok::<_, objects::Raised>(rt.raise(Exc::BlockingIOError, ErrArg::Args(args)))
    })();
    match result {
        Ok(error) | Err(error) => error,
    }
}

fn flush_write(rt: &mut Rt, this: Value, window: &[u8]) -> PyResult<()> {
    if let Some(end) = state(&this).write_end.get()
        && state(&this).write_start.get() < end
    {
        let rewind = raw_offset(this) + state(&this).pos.get() as i64
            - state(&this).write_start.get() as i64;
        if rewind != 0 {
            raw_seek(rt, this, -rewind, 1)?;
            state(&this)
                .raw_pos
                .set(state(&this).raw_pos.get() - rewind);
        }
        while state(&this).write_start.get() < end {
            let start = state(&this).write_start.get();
            let Some(n) = raw_write(rt, this, &window[start..end])? else {
                return Err(blocking(rt, this, 0));
            };
            state(&this).write_start.set(start + n);
            state(&this).raw_pos.set((start + n) as i64);
            // A partial write may have been cut short by a signal: run its handlers before
            // blocking again (CPython's `_bufferedwriter_flush_unlocked`).
            check_signals(rt)?;
        }
    }
    state(&this).write_start.set(0);
    state(&this).write_end.set(None);
    Ok(())
}

fn flush_rewind(rt: &mut Rt, this: Value, window: &[u8]) -> PyResult<()> {
    flush_write(rt, this, window)?;
    if state(&this).kind.readable() {
        let result = raw_seek(rt, this, -raw_offset(this), 1);
        state(&this).read_end.set(None);
        result?;
    }
    Ok(())
}

fn flush(rt: &mut Rt, this: Value) -> PyResult<Value> {
    initialized(rt, this)?;
    if !state(&this).kind.writable() {
        let _busy = enter(rt, &this)?;
        let raw = raw(rt, this)?;
        return call_method(rt, raw, "flush", &[]);
    }
    locked(
        rt,
        this,
        "flush of closed file",
        true,
        |rt, this, window| {
            flush_rewind(rt, this, window)?;
            Ok(Value::NONE)
        },
    )
}

fn read_size(rt: &mut Rt, args: &[Value], allow_none: bool) -> PyResult<isize> {
    let value = args.first().copied().unwrap_or(Value::MISSING);
    if value.is_missing() || (allow_none && value.is_none()) {
        return Ok(-1);
    }
    if allow_none {
        // `_Py_convert_optional_to_ssize_t`, with its message for a non-index.
        super::size(rt, value)
    } else {
        ssize(rt, value)
    }
}

fn take_available(this: Value, window: &[u8], n: usize, output: &mut Vec<u8>) -> usize {
    let n = n.min(ahead(this));
    let pos = state(&this).pos.get();
    output.extend_from_slice(&window[pos..pos + n]);
    state(&this).pos.set(pos + n);
    n
}

fn read_all(rt: &mut Rt, this: Value, window: &[u8]) -> PyResult<Value> {
    let mut output = Vec::new();
    take_available(this, window, ahead(this), &mut output);
    if state(&this).kind.writable() {
        flush_rewind(rt, this, window)?;
    }
    state(&this).read_end.set(None);
    let raw = raw(rt, this)?;
    let readall_name = objects::intern::intern_static(rt, "readall")?;
    if let Some(readall) = attribute::getattr_opt(rt, raw, readall_name)? {
        let result = call::call(rt, readall, &[], Value::NONE)?;
        if !result.is_none() && Gc::<bytes::Bytes>::downcast(result).is_none() {
            return Err(rt.raise(Exc::TypeError, "readall() should return bytes"));
        }
        if output.is_empty() {
            return Ok(result);
        }
        if let Some(bytes) = Gc::<bytes::Bytes>::downcast(result) {
            output.extend_from_slice(bytes::as_bytes(&bytes));
        }
        return bytes::from_bytes(rt, &output);
    }
    loop {
        let result = call_method(rt, raw, "read", &[])?;
        if result.is_none() {
            return if output.is_empty() {
                Ok(Value::NONE)
            } else {
                bytes::from_bytes(rt, &output)
            };
        }
        let Some(data) = Gc::<bytes::Bytes>::downcast(result) else {
            return Err(rt.raise(Exc::TypeError, "read() should return bytes"));
        };
        let data = bytes::as_bytes(&data);
        if data.is_empty() {
            return if output.is_empty() {
                Ok(result)
            } else {
                bytes::from_bytes(rt, &output)
            };
        }
        output.extend_from_slice(data);
        advanced(this, data.len());
    }
}

fn read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let n = read_size(rt, args, true)?;
    if n < -1 {
        return Err(rt.raise(Exc::ValueError, "read length must be non-negative or -1"));
    }
    if n == -1 {
        let _busy = lock_stream(rt, &this, "read of closed file", true)?;
        return with_window(rt, this, |rt, this, window| read_all(rt, this, window));
    }
    let n = n as usize;
    locked(rt, this, "read of closed file", true, |rt, this, window| {
        let pos = state(&this).pos.get();
        if n <= ahead(this) {
            // CPython's `_bufferedreader_read_fast`: the bytes straight from the window.
            let result = bytes::from_bytes(rt, &window[pos..pos + n])?;
            state(&this).pos.set(pos + n);
            return Ok(result);
        }
        let result = bytes::from_filled(rt, n, |rt, out| read_generic(rt, this, window, out))?;
        Ok(result.unwrap_or(Value::NONE))
    })
}

/// CPython's `_bufferedreader_read_generic` into the payload of the result: the window's
/// bytes, then whole blocks read straight into the payload, then the tail through the window.
/// `Err(())` when a non-blocking raw would block before any byte arrived.
fn read_generic(
    rt: &mut Rt,
    this: Value,
    window: &mut Vec<u8>,
    out: &mut [MaybeUninit<u8>],
) -> PyResult<Result<usize, ()>> {
    let pos = state(&this).pos.get();
    let mut written = ahead(this);
    out[..written].write_copy_of_slice(&window[pos..pos + written]);
    state(&this).pos.set(pos + written);
    if state(&this).kind.writable() {
        flush_rewind(rt, this, window)?;
    }
    state(&this).read_end.set(None);
    let capacity = window.len();
    loop {
        let length = (out.len() - written) / capacity * capacity;
        if length == 0 {
            break;
        }
        match read_raw_uninit(rt, this, &mut out[written..written + length])? {
            Some(n) if n > 0 => written += n,
            result => return Ok(cut_short(result, written)),
        }
    }
    state(&this).pos.set(0);
    state(&this).raw_pos.set(0);
    state(&this).read_end.set(Some(0));
    while written < out.len() && state(&this).read_end.get().unwrap_or(0) < capacity {
        match fill(rt, this, window)? {
            Some(n) if n > 0 => {
                let pos = state(&this).pos.get();
                let n = ahead(this).min(out.len() - written);
                out[written..written + n].write_copy_of_slice(&window[pos..pos + n]);
                state(&this).pos.set(pos + n);
                written += n;
            }
            result => return Ok(cut_short(result, written)),
        }
    }
    Ok(Ok(written))
}

/// The outcome of a read cut short by EOF (`Some(0)`) or by a raw that would block (`None`):
/// the count read, or `Err(())` when blocking left nothing to return.
const fn cut_short(result: Option<usize>, written: usize) -> Result<usize, ()> {
    if result.is_none() && written == 0 {
        Err(())
    } else {
        Ok(written)
    }
}

fn read1(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = read1_from_window(rt, this, args) {
        return result;
    }
    let n = read_size(rt, args, false)?;
    locked(rt, this, "read of closed file", true, |rt, this, window| {
        let n = if n < 0 { window.len() } else { n as usize };
        if n == 0 {
            return bytes::from_bytes(rt, &[]);
        }
        let available = ahead(this);
        if available > 0 {
            let pos = state(&this).pos.get();
            let n = n.min(available);
            let result = bytes::from_bytes(rt, &window[pos..pos + n])?;
            state(&this).pos.set(pos + n);
            return Ok(result);
        }
        if state(&this).kind.writable() {
            flush_rewind(rt, this, window)?;
        }
        state(&this).read_end.set(None);
        let result = bytes::from_filled(rt, n, |rt, out| {
            Ok(Ok::<_, core::convert::Infallible>(
                read_raw_uninit(rt, this, out)?.unwrap_or(0),
            ))
        })?;
        let Ok(result) = result;
        Ok(result)
    })
}

/// CPython's `_buffered_readline`: finds the line in the window with one `memchr`, and
/// otherwise refills the window in place until a newline, `limit` bytes, or EOF.
fn readline_window(
    rt: &mut Rt,
    this: Value,
    window: &mut Vec<u8>,
    mut limit: isize,
) -> PyResult<Value> {
    let start = state(&this).pos.get();
    let mut n = ahead(this);
    if limit >= 0 {
        n = n.min(limit as usize);
    }
    let available = &window[start..start + n];
    if let Some(index) = memchr::memchr(b'\n', available) {
        let result = bytes::from_bytes(rt, &available[..=index])?;
        state(&this).pos.set(start + index + 1);
        return Ok(result);
    }
    if limit >= 0 && n == limit as usize {
        let result = bytes::from_bytes(rt, available)?;
        state(&this).pos.set(start + n);
        return Ok(result);
    }
    let mut output = available.to_vec();
    state(&this).pos.set(start + n);
    if limit >= 0 {
        limit -= n as isize;
    }
    if state(&this).kind.writable() {
        flush_rewind(rt, this, window)?;
    }
    loop {
        state(&this).read_end.set(None);
        state(&this).pos.set(0);
        let n = match fill(rt, this, window)? {
            Some(n) if n > 0 => n,
            _ => break,
        };
        let n = if limit >= 0 { n.min(limit as usize) } else { n };
        if let Some(index) = memchr::memchr(b'\n', &window[..n]) {
            output.extend_from_slice(&window[..=index]);
            state(&this).pos.set(index + 1);
            break;
        }
        output.extend_from_slice(&window[..n]);
        if limit >= 0 && n == limit as usize {
            state(&this).pos.set(n);
            break;
        }
        state(&this).pos.set(n);
        if limit >= 0 {
            limit -= n as isize;
        }
    }
    bytes::from_bytes(rt, &output)
}

fn readline(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let limit = super::size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    locked(
        rt,
        this,
        "readline of closed file",
        true,
        |rt, this, window| readline_window(rt, this, window, limit),
    )
}

// A complete line already in the window needs neither a raw callback nor a refill.
fn next_in_window(rt: &mut Rt, this: Value) -> Option<PyResult<Value>> {
    readline_from_window(rt, this, &[])
}

/// CPython's `buffered_iternext`: exact readers scan natively, subclasses honour `readline`.
fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // SAFETY: installed methods receive the runtime embedded in a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let exact = vm.is_registered_exact(this, &BUFFERED_READER)
        || vm.is_registered_exact(this, &BUFFERED_RANDOM);
    let line = if exact {
        locked(
            rt,
            this,
            "readline of closed file",
            true,
            |rt, this, window| readline_window(rt, this, window, -1),
        )?
    } else {
        call_method(rt, this, "readline", &[])?
    };
    let Some(data) = Gc::<bytes::Bytes>::downcast(line) else {
        return Err(rt.raise(
            Exc::OSError,
            format!(
                "readline() should have returned a bytes object, not '{}'",
                rt.type_name(line)
            ),
        ));
    };
    if bytes::as_bytes(&data).is_empty() {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    Ok(line)
}

fn peek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(size) = args.first() {
        ssize(rt, *size)?;
    }
    locked(rt, this, "peek of closed file", true, |rt, this, window| {
        if state(&this).kind.writable() {
            flush_rewind(rt, this, window)?;
        }
        if ahead(this) == 0 {
            state(&this).read_end.set(None);
            fill(rt, this, window)?;
            state(&this).pos.set(0);
        }
        let pos = state(&this).pos.get();
        bytes::from_bytes(rt, &window[pos..pos + ahead(this)])
    })
}

fn view_window(rt: &mut Rt, view: Value, start: usize, length: usize) -> PyResult<Value> {
    let end = int::from_i64(rt, (start + length) as i64)?;
    let start = int::from_i64(rt, start as i64)?;
    let range = slice::new(rt, start, end, Value::NONE)?;
    let view = container::getitem(rt, view, range)?;
    buffer::anonymous_memoryview(rt, view)
}

/// Copies `data` into the target `readinto` pinned, at `offset`.
fn copy_to_target(target: &mut RawSliceMut, offset: usize, data: &[u8]) {
    // SAFETY: `readinto` keeps the target exported (pinned, not resizable) for its whole call;
    // this slice ends with the copy, before any Python code can run.
    let target = unsafe { target.as_mut_slice() };
    target[offset..offset + data.len()].copy_from_slice(data);
}

/// Copies `out.len()` bytes from `offset` of the source `write` pinned.
fn copy_from_source(source: *const [u8], offset: usize, out: &mut [u8]) {
    // SAFETY: `write` keeps the source exported (pinned, not resizable) for its whole call;
    // this borrow ends with the copy, before any Python code can run.
    let source = unsafe { &*source };
    out.copy_from_slice(&source[offset..offset + out.len()]);
}

fn release_view<R>(rt: &mut Rt, view: Value, result: PyResult<R>) -> PyResult<R> {
    let exception = if result.is_err() {
        rt.take_exception()
    } else {
        Value::NONE
    };
    let released = call_method(rt, view, "release", &[]);
    if !exception.is_none() {
        rt.clear_exception();
        return Err(rt.raise_value(exception));
    }
    released?;
    result
}

/// A read with bytes ahead ignores the raw closed flag, but must preserve any
/// exception or side effect of looking it up. Both exact raw types have native getters.
fn window_closed_is_plain(rt: &mut Rt, s: &Buffered) -> bool {
    s.raw_file.get()
        || (s.raw_bytes.get() && super::memory::bytes_closed_direct(s.raw.get()).is_some())
        || raw_base_closed(rt, s.raw.get()).is_some()
}

/// Takes a free window lock when the raw stream's closed check cannot run Python.
/// Reads may consume buffered data even if the raw stream has since been closed.
fn fast_stream<'a>(rt: &mut Rt, this: &'a Value) -> Option<(&'a Buffered, NativeGuard<'a>)> {
    let s = native::get::<Buffered>(this)?;
    if !s.initialized.get() {
        return None;
    }
    let guard = s.lock.try_lock(rt)?;
    if !window_closed_is_plain(rt, s) {
        return None;
    }
    Some((s, guard))
}

/// The bytes read ahead in the window: `(pos, count)`, `None` when there are none (the only
/// case where a read's closed check can fail).
fn ahead_span(s: &Buffered) -> Option<(usize, usize)> {
    let pos = s.pos.get();
    let end = s.read_end.get()?;
    (end > pos).then(|| (pos, end - pos))
}

/// Consume an already-buffered prefix exactly as native `readline` would. The body
/// must not run Python or block; a decline consumes nothing, so normal `readline`
/// remains responsible for refills and user-defined methods or `closed` getters.
pub(crate) fn consume_read_ahead(
    rt: &mut Rt,
    reader: Value,
    body: impl FnOnce(&mut Rt, &[u8]) -> PyResult<Option<(usize, Value)>>,
) -> PyResult<Value> {
    // SAFETY: like `next_entry`, this builtin runs on a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.tracing_active() || !vm.is_registered_exact(reader, &BUFFERED_READER)
        || objects::attrs::existing_dict(rt, reader).is_some()
        || rt.thread().pending_poll() != 0
    {
        return Ok(Value::NONE);
    }
    let Some((s, _lock)) = fast_stream(rt, &reader) else { return Ok(Value::NONE) };
    let Some((pos, available)) = ahead_span(s) else { return Ok(Value::NONE) };
    let window = s.buffer.borrow();
    let Some((taken, result)) = body(rt, &window[pos..pos + available])? else {
        return Ok(Value::NONE);
    };
    debug_assert!(taken <= available);
    s.pos.set(pos + taken);
    black_box(reader);
    Ok(result)
}

/// `read(n)` served from the window's read-ahead bytes (CPython's
/// `_bufferedreader_read_fast`), without the general path's lock and payload bookkeeping.
fn read_from_window(rt: &mut Rt, this: Value, args: &[Value]) -> Option<PyResult<Value>> {
    let n = args.first().filter(|n| n.is_int())?.as_int();
    let n = usize::try_from(n).ok()?;
    let (s, _lock) = fast_stream(rt, &this)?;
    let (pos, available) = ahead_span(s)?;
    if n > available {
        return None;
    }
    copy_window_bytes(rt, &this, s, pos, n)
}

fn read1_from_window(rt: &mut Rt, this: Value, args: &[Value]) -> Option<PyResult<Value>> {
    let limit = match args.first() {
        None => -1,
        Some(arg) if arg.is_int() => arg.as_int(),
        Some(_) => return None,
    };
    let (s, _lock) = fast_stream(rt, &this)?;
    let (pos, available) = ahead_span(s)?;
    let n = usize::try_from(limit).map_or(available, |limit| limit.min(available));
    copy_window_bytes(rt, &this, s, pos, n)
}

fn copy_window_bytes(
    rt: &mut Rt,
    this: &Value,
    s: &Buffered,
    pos: usize,
    n: usize,
) -> Option<PyResult<Value>> {
    let window = s.buffer.borrow();
    let data = window.get(pos..pos + n)?;
    let result = bytes::from_bytes(rt, data);
    drop(window);
    if result.is_ok() {
        s.pos.set(pos + n);
    }
    black_box(*this);
    Some(result)
}

/// `readline(limit)` of a line the window holds whole.
fn readline_from_window(rt: &mut Rt, this: Value, args: &[Value]) -> Option<PyResult<Value>> {
    let limit = match args.first() {
        None => -1,
        Some(limit) if limit.is_none() => -1,
        Some(limit) if limit.is_int() => limit.as_int(),
        Some(_) => return None,
    };
    let (s, _lock) = fast_stream(rt, &this)?;
    let (pos, mut n) = ahead_span(s)?;
    if let Ok(limit) = usize::try_from(limit) {
        n = n.min(limit);
    }
    let window = s.buffer.borrow();
    let available = window.get(pos..pos + n)?;
    let length = match memchr::memchr(b'\n', available) {
        Some(index) => index + 1,
        None if usize::try_from(limit) == Ok(n) => n,
        None => return None,
    };
    let line = bytes::from_bytes(rt, &available[..length]);
    drop(window);
    if line.is_ok() {
        s.pos.set(pos + length);
    }
    black_box(this);
    Some(line)
}

/// `readinto` of an exact `bytearray` the window's bytes fill entirely: no Python code or GIL
/// release can run while its storage is written, so it needs no export.
fn readinto_from_window(rt: &mut Rt, this: Value, target: Value) -> Option<PyResult<Value>> {
    if !rt.is_exact(target, objects::BuiltinType::ByteArray) {
        return None;
    }
    let array = Gc::<bytes::ByteArray>::downcast(target)?;
    let length = bytes::len(target)?;
    let (s, _lock) = fast_stream(rt, &this)?;
    let (pos, available) = ahead_span(s)?;
    if length > available {
        return None;
    }
    let window = s.buffer.borrow();
    let data = window.get(pos..pos + length)?;
    if length > 0 {
        // SAFETY: the exact bytearray, rooted by the caller, holds `length` initialized bytes
        // at its data pointer, which cannot change before the copy (nothing runs between).
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), bytes::array_data_ptr(array), length);
        }
    }
    drop(window);
    s.pos.set(pos + length);
    black_box(target);
    Some(int::from_i64(rt, length as i64))
}

/// The bytes of an exact `bytes`, `bytearray` or C-contiguous byte-addressed `memoryview`,
/// read without an export: the caller copies them before anything can run.
fn plain_source(rt: &Rt, source: Value) -> Option<*const [u8]> {
    if rt.is_exact(source, objects::BuiltinType::Bytes) {
        let data = Gc::<bytes::Bytes>::downcast(source)?;
        return Some(core::ptr::from_ref(bytes::as_bytes(&data)));
    }
    if rt.is_exact(source, objects::BuiltinType::ByteArray) {
        let array = Gc::<bytes::ByteArray>::downcast(source)?;
        let length = bytes::len(source)?;
        let data = if length == 0 {
            core::ptr::NonNull::<u8>::dangling().as_ptr()
        } else {
            bytes::array_data_ptr(array)
        };
        return Some(core::ptr::slice_from_raw_parts(data, length));
    }
    let parts = buffer::raw_parts(&source)?;
    let contiguous = match (parts.shape, parts.strides) {
        ([], []) => true,
        ([_], [stride]) => *stride == parts.itemsize as isize,
        _ => false,
    };
    if !contiguous {
        return None;
    }
    let data = if parts.len == 0 {
        core::ptr::NonNull::<u8>::dangling().as_ptr()
    } else {
        parts.buf
    };
    Some(core::ptr::slice_from_raw_parts(data, parts.len))
}

/// `write(b)` of bytes that fit the window as it stands (the first branch of CPython's
/// `_io__Buffered_write_impl`), for a plain source over an open exact `FileIO`.
fn write_to_window(rt: &mut Rt, this: Value, source: Value) -> Option<PyResult<Value>> {
    let data = plain_source(rt, source)?;
    let (s, _lock) = fast_stream(rt, &this)?;
    if !s.raw_file.get() || !s.live.get() || super::file::known_closed(s.raw.get()) {
        return None;
    }
    let length = data.len();
    let pos = window_fit(s, length)?;
    // SAFETY: `plain_source` read the span of the caller-rooted source just now; nothing has
    // run since that could resize or release it.
    append_in_window(this, s, pos, unsafe { &*data })?;
    black_box(source);
    Some(int::from_i64(rt, length as i64))
}

/// Where `length` bytes go in the window as it stands when they fit it (CPython's
/// `_io__Buffered_write_impl` first branch: no raw write); `None` otherwise.
#[inline]
fn window_fit(s: &Buffered, length: usize) -> Option<usize> {
    let capacity = s.buffer.try_borrow().ok()?.len();
    let reset = s.read_end.get().is_none() && s.write_end.get().is_none();
    let pos = if reset { 0 } else { s.pos.get() };
    (length < capacity && length <= capacity - pos).then_some(pos)
}

/// Appends `data` at `pos` ([`window_fit`]) and moves the write span and position as
/// CPython's first write branch does.
#[inline]
fn append_in_window(this: Value, s: &Buffered, pos: usize, data: &[u8]) -> Option<()> {
    let mut window = s.buffer.try_borrow_mut().ok()?;
    if s.read_end.get().is_none() && s.write_end.get().is_none() {
        s.pos.set(0);
        s.raw_pos.set(0);
    }
    let length = data.len();
    window[pos..pos + length].copy_from_slice(data);
    drop(window);
    let write_end = s.write_end.get();
    if write_end.is_none() || s.write_start.get() > pos {
        s.write_start.set(pos);
    }
    adjust_position(this, pos + length);
    s.write_end
        .set(Some(write_end.unwrap_or(0).max(pos + length)));
    Some(())
}

/// `writer.write(data)` of a TextIOWrapper's pending bytes, preflighted to land in the window
/// of an exact buffered writer over an open exact `FileIO`: no raw write, no lock wait and no
/// Python (the bytes object the text layer would pass is never observable).
pub(super) struct WindowWrite<'a> {
    stream: &'a Buffered,
    writer: Value,
    pos: usize,
}

impl WindowWrite<'_> {
    /// Appends `data`, of the length preflighted.
    pub(super) fn write(self, data: &[u8]) {
        let appended = append_in_window(self.writer, self.stream, self.pos, data);
        debug_assert!(appended.is_some(), "a preflighted window append");
    }
}

/// Preflights [`WindowWrite`] of `length` bytes into `writer`, an exact `BufferedWriter`
/// (not reading ahead) whose raw stream is the exact `FileIO` `raw`. An instance dict (which
/// could shadow `write`), a held lock, a pending poll or bytes that do not fit go through
/// normal I/O.
pub(super) fn window_write<'a>(
    rt: &Rt,
    writer: &'a Value,
    raw: Value,
    length: usize,
) -> Option<WindowWrite<'a>> {
    let s = native::get::<Buffered>(writer)?;
    if s.raw.get() != raw
        || !s.raw_file.get()
        || !s.initialized.get()
        || !s.live.get()
        || !s.lock.is_free()
        || s.read_end.get().is_some()
        || super::file::known_closed(raw)
        || rt.thread().pending_poll() != 0
        || objects::attrs::existing_dict(rt, *writer).is_some()
    {
        return None;
    }
    let pos = window_fit(s, length)?;
    Some(WindowWrite {
        stream: s,
        writer: *writer,
        pos,
    })
}

/// Runs a method's general path with the payload checked first and its accounting synced
/// after (what the `io_*` wrappers do).
fn checked(
    rt: &mut Rt,
    this: Value,
    body: impl FnOnce(&mut Rt, Value) -> PyResult<Value>,
) -> PyResult<Value> {
    super::validate_payload::<Buffered>(rt, this)?;
    let result = body(rt, this);
    super::sync_payload::<Buffered>(rt, this)?;
    result
}

fn read_entry(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = read_from_window(rt, this, args) {
        return result;
    }
    checked(rt, this, |rt, this| read(rt, this, args))
}

fn readline_entry(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = readline_from_window(rt, this, args) {
        return result;
    }
    checked(rt, this, |rt, this| readline(rt, this, args))
}

fn next_entry(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // SAFETY: installed methods receive the runtime embedded in a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    // A subclass's `readline` decides its lines.
    if (vm.is_registered_exact(this, &BUFFERED_READER)
        || vm.is_registered_exact(this, &BUFFERED_RANDOM))
        && let Some(result) = readline_from_window(rt, this, &[])
    {
        return result;
    }
    checked(rt, this, next)
}

fn readinto_entry(rt: &mut Rt, this: Value, target: Value) -> PyResult<Value> {
    if let Some(result) = readinto_from_window(rt, this, target) {
        return result;
    }
    checked(rt, this, |rt, this| {
        readinto_generic(rt, this, target, false)
    })
}

fn readinto1_entry(rt: &mut Rt, this: Value, target: Value) -> PyResult<Value> {
    if let Some(result) = readinto_from_window(rt, this, target) {
        return result;
    }
    checked(rt, this, |rt, this| {
        readinto_generic(rt, this, target, true)
    })
}

fn write_entry(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    if let Some(result) = write_to_window(rt, this, source) {
        return result;
    }
    checked(rt, this, |rt, this| write(rt, this, source))
}

fn readinto_generic(rt: &mut Rt, this: Value, target: Value, once: bool) -> PyResult<Value> {
    // The target stays exported for the whole call, as CPython's `w*` argument does: the
    // window's bytes are copied straight into it.
    let acquired = buffer::get(rt, target, BufferFlags::WRITABLE).map(buffer::BufferView::detach);
    let pinned = match acquired {
        Ok(pinned) => pinned,
        Err(_) if rt.pending_matches(Exc::TypeError) || rt.pending_matches(Exc::BufferError) => {
            rt.clear_exception();
            let method = if once { "readinto1" } else { "readinto" };
            let target_type = if target.is_none() {
                "None".to_owned()
            } else {
                rt.type_name(target).to_string()
            };
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{method}() argument must be read-write bytes-like object, not {target_type}"
                ),
            ));
        }
        Err(error) => return Err(error),
    };
    // `get` validated a writable C-contiguous export.
    let mut raw_target = pinned
        .as_raw_mut()
        .expect("pinned contiguous writable view");
    let length = pinned.nbytes();
    let result = locked(
        rt,
        this,
        "readinto of closed file",
        true,
        |rt, this, window| {
            let mut written = ahead(this).min(length);
            if written > 0 {
                let pos = state(&this).pos.get();
                copy_to_target(&mut raw_target, 0, &window[pos..pos + written]);
                state(&this).pos.set(pos + written);
            }
            if written == length {
                return int::from_i64(rt, written as i64);
            }
            if state(&this).kind.writable() {
                flush_rewind(rt, this, window)?;
            }
            state(&this).read_end.set(None);
            state(&this).pos.set(0);
            while written < length {
                let remaining = length - written;
                let n = if remaining > window.len() {
                    read_into_target(rt, this, target, &mut raw_target, written, remaining)?
                } else if !(once && written > 0) {
                    let n = fill(rt, this, window)?;
                    if let Some(n) = n.filter(|n| *n > 0) {
                        let n = n.min(remaining);
                        let pos = state(&this).pos.get();
                        copy_to_target(&mut raw_target, written, &window[pos..pos + n]);
                        state(&this).pos.set(pos + n);
                        written += n;
                        continue;
                    }
                    n
                } else {
                    Some(0)
                };
                match n {
                    Some(0) => break,
                    None if written == 0 => return Ok(Value::NONE),
                    None => break,
                    Some(n) => written += n,
                }
                if once {
                    break;
                }
            }
            int::from_i64(rt, written as i64)
        },
    );
    pinned.release(rt);
    result
}

/// A raw read of `target[start..start + length]` (CPython's `_bufferedreader_raw_read` into
/// the caller's buffer): an exact `FileIO` reads straight into the pinned bytes, any other
/// raw gets a memoryview of the span.
fn read_into_target(
    rt: &mut Rt,
    this: Value,
    target: Value,
    raw_target: &mut RawSliceMut,
    start: usize,
    length: usize,
) -> PyResult<Option<usize>> {
    let raw_stream = raw(rt, this)?;
    // SAFETY: `readinto` keeps the target exported (pinned, not resizable) for its whole call;
    // this slice ends with the read, which runs no Python code.
    let data = unsafe { raw_target.as_mut_slice() };
    if let Some(result) =
        super::file::exact_readinto(rt, raw_stream, &mut data[start..start + length])
    {
        return counted(this, result);
    }
    let view = buffer::memoryview_with_flags(rt, target, buffer::BufferFlags::WRITABLE)?;
    let result = view_window(rt, view, start, length)
        .and_then(|window| raw_read_into(rt, this, window, length));
    release_view(rt, view, result)
}

fn write(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    // The source stays exported for the whole call, as CPython's `y*` argument does: its
    // bytes are copied straight into the window.
    buffer::with_contiguous_export(rt, source, |rt, data| {
        locked(
            rt,
            this,
            "write to closed file",
            false,
            |rt, this, window| write_window(rt, this, source, data, window),
        )
    })
}

/// CPython's `_io__Buffered_write_impl` with the lock held and `data` pinned.
fn write_window(
    rt: &mut Rt,
    this: Value,
    source: Value,
    data: *const [u8],
    window: &mut [u8],
) -> PyResult<Value> {
    let length = data.len();
    let s = state(&this);
    if s.read_end.get().is_none() && s.write_end.get().is_none() {
        s.pos.set(0);
        s.raw_pos.set(0);
    }
    let pos = s.pos.get();
    let available = window.len() - pos;
    if length <= available && length < window.len() {
        copy_from_source(data, 0, &mut window[pos..pos + length]);
        let write_end = s.write_end.get();
        if write_end.is_none() || s.write_start.get() > pos {
            s.write_start.set(pos);
        }
        adjust_position(this, pos + length);
        s.write_end
            .set(Some(write_end.unwrap_or(0).max(pos + length)));
        return int::from_i64(rt, length as i64);
    }
    if let Err(error) = flush_write(rt, this, window) {
        if !rt.pending_matches(Exc::BlockingIOError) {
            return Err(error);
        }
        if state(&this).kind.readable() {
            state(&this).read_end.set(None);
        }
        let start = state(&this).write_start.get();
        let end = state(&this).write_end.get().unwrap_or(start);
        window.copy_within(start..end, 0);
        let end = end - start;
        state(&this).write_end.set(Some(end));
        state(&this)
            .raw_pos
            .set(state(&this).raw_pos.get() - start as i64);
        state(&this).pos.set(state(&this).pos.get() - start);
        state(&this).write_start.set(0);
        let available = (window.len() - end).min(length);
        // Python never runs with a stale pending error while accepting the next chunk.
        rt.clear_exception();
        copy_from_source(data, 0, &mut window[end..end + available]);
        state(&this).write_end.set(Some(end + available));
        state(&this).pos.set(state(&this).pos.get() + available);
        return if available == length {
            int::from_i64(rt, length as i64)
        } else {
            Err(blocking(rt, this, available))
        };
    }
    let offset = raw_offset(this);
    if offset != 0 {
        raw_seek(rt, this, -offset, 1)?;
        state(&this)
            .raw_pos
            .set(state(&this).raw_pos.get() - offset);
    }
    let view = buffer::memoryview_with_flags(rt, source, buffer::BufferFlags::SIMPLE)?;
    let result = write_through(rt, this, view, data, window);
    release_view(rt, view, result)
}

/// The part of a write too large for the window: whole blocks go to raw through readonly
/// views of the source, the tail into the window.
fn write_through(
    rt: &mut Rt,
    this: Value,
    source: Value,
    data: *const [u8],
    window: &mut [u8],
) -> PyResult<Value> {
    let mut written = 0;
    let mut remaining = data.len();
    while remaining >= window.len() {
        let view = view_window(rt, source, written, remaining)?;
        let view = call_method(rt, view, "toreadonly", &[])?;
        match raw_write_view(rt, this, view, remaining)? {
            Some(n) => {
                written += n;
                remaining -= n;
                // As above (CPython's `_io__Buffered_write_impl`).
                check_signals(rt)?;
            }
            None if remaining > window.len() => {
                let capacity = window.len();
                copy_from_source(data, written, window);
                state(&this).raw_pos.set(0);
                adjust_position(this, capacity);
                state(&this).write_start.set(0);
                state(&this).write_end.set(Some(capacity));
                return Err(blocking(rt, this, written + capacity));
            }
            None => break,
        }
    }
    if state(&this).kind.readable() {
        state(&this).read_end.set(None);
    }
    if remaining > 0 {
        copy_from_source(data, written, &mut window[..remaining]);
        written += remaining;
    }
    state(&this).write_start.set(0);
    state(&this).write_end.set(Some(remaining));
    adjust_position(this, remaining);
    state(&this).raw_pos.set(0);
    int::from_i64(rt, written as i64)
}

fn tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    initialized(rt, this)?;
    let pos = raw_tell(rt, this)?;
    let pos = pos.checked_sub(raw_offset(this)).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })?;
    int::from_i64(rt, pos.max(0))
}

fn seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    initialized(rt, this)?;
    let whence = if args.len() > 1 {
        let value = number::index(rt, args[1])?;
        int::to_i64(value)
            .and_then(|value| i32::try_from(value).ok())
            .map(i64::from)
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C int",
                )
            })?
    } else {
        0
    };
    if !(0..=4).contains(&whence) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("whence value {whence} unsupported"),
        ));
    }
    if is_closed(rt, this)? && ahead(this) == 0 {
        return Err(rt.raise(Exc::ValueError, "seek of closed file"));
    }
    let raw = raw(rt, this)?;
    capability(rt, raw, "seekable", "File or stream is not seekable.")?;
    let target = offset(rt, args[0])?;
    if whence <= 1 && state(&this).kind.readable() {
        let current = match state(&this).absolute.get() {
            Some(pos) => pos,
            None => raw_tell(rt, this)?,
        };
        let available = ahead(this) as i64;
        if available > 0 {
            let delta = if whence == 0 {
                current
                    .checked_sub(raw_offset(this))
                    .and_then(|pos| target.checked_sub(pos))
            } else {
                Some(target)
            };
            if let Some(delta) = delta {
                let pos = state(&this).pos.get() as i64;
                if delta >= -pos && delta <= available {
                    state(&this).pos.set((pos + delta) as usize);
                    let pos = current
                        .checked_sub(available)
                        .and_then(|pos| pos.checked_add(delta))
                        .ok_or_else(|| {
                            rt.raise(
                                Exc::ValueError,
                                "cannot fit 'int' into an offset-sized integer",
                            )
                        })?;
                    return int::from_i64(rt, pos.max(0));
                }
            }
        }
    }
    let _busy = enter(rt, &this)?;
    with_window(rt, this, |rt, this, window| {
        if state(&this).kind.writable() {
            flush_write(rt, this, window)?;
        }
        let target = if whence == 1 {
            target.checked_sub(raw_offset(this)).ok_or_else(|| {
                rt.raise(
                    Exc::ValueError,
                    "cannot fit 'int' into an offset-sized integer",
                )
            })?
        } else {
            target
        };
        let pos = raw_seek(rt, this, target, whence)?;
        state(&this).raw_pos.set(-1);
        if state(&this).kind.readable() {
            state(&this).read_end.set(None);
        }
        int::from_i64(rt, pos)
    })
}

fn truncate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let pos = args.first().copied().unwrap_or(Value::NONE);
    locked(
        rt,
        this,
        "truncate of closed file",
        true,
        |rt, this, window| {
            if !state(&this).kind.writable() {
                return Err(unsupported(rt, "truncate"));
            }
            flush_rewind(rt, this, window)?;
            let raw = raw(rt, this)?;
            let result = call_method(rt, raw, "truncate", &[pos])?;
            if raw_tell(rt, this).is_err() {
                rt.clear_exception();
            }
            Ok(result)
        },
    )
}

fn chain_close_result(rt: &mut Rt, earlier: Value, result: PyResult<Value>) -> PyResult<Value> {
    if earlier.is_none() {
        return result;
    }
    if result.is_err() {
        let current = rt.take_exception();
        set_exception_attr(rt, current, "__context__", earlier)?;
        Err(rt.raise_value(current))
    } else {
        Err(rt.raise_value(earlier))
    }
}

fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    initialized(rt, this)?;
    {
        let _busy = enter(rt, &this)?;
        let raw = raw(rt, this)?;
        let closed = raw_closed(rt, raw)?;
        if number::truthy(rt, closed)? {
            return Ok(Value::NONE);
        }
    }
    // Dispatch through Python so a subclass's flush override participates in close.
    let flushed = call_method(rt, this, "flush", &[]);
    let earlier = if flushed.is_err() {
        rt.take_exception()
    } else {
        Value::NONE
    };
    let result = (|| {
        let _busy = enter(rt, &this)?;
        let raw = raw(rt, this)?;
        let result = call_method(rt, raw, "close", &[]);
        recycle_window(mem::take(&mut *state(&this).buffer.borrow_mut()));
        super::sync_payload::<Buffered>(rt, this)?;
        state(&this).live.set(false);
        state(&this).read_end.set(Some(0));
        state(&this).pos.set(0);
        super::mark_closed(rt, this);
        result
    })();
    let result = chain_close_result(rt, earlier, result);
    if result.is_ok() && !super::finalized(this) {
        withdraw_closed(rt, this)?;
    }
    result
}

/// After a successful `close()`: withdraws the stream from finalization
/// ([`super::withdraw_over`]) when `IOBase`'s finalizer could only find it closed: its
/// `closed` is this native type's, which reads the raw stream's, and that raw stream stays
/// closed until reinitialized ([`super::closed_until_reinit`]). Reinitializing the stream, or
/// a native raw stream under it, registers it again.
fn withdraw_closed(rt: &mut Rt, this: Value) -> PyResult<()> {
    let stream = state(&this);
    let raw = stream.raw.get();
    if !stream.initialized.get() {
        return Ok(());
    }
    let native = native_type(rt, stream.kind);
    let name = super::closed_name(rt)?;
    if super::reads_native_closed(rt, this, name, native) {
        super::withdraw_over(rt, this, raw)?;
    }
    Ok(())
}

/// The native class of a buffered stream of `kind`.
fn native_type(rt: &mut Rt, kind: Kind) -> Gc<Type> {
    ty(
        rt,
        match kind {
            Kind::Reader => &BUFFERED_READER,
            Kind::Writer => &BUFFERED_WRITER,
            Kind::Random => &BUFFERED_RANDOM,
        },
    )
}

/// For [`super::closed_until_reinit`]: the raw stream under `this` and this stream's native
/// class when `this` is an initialized buffered stream marked closed by its `close()`.
pub(super) fn inner_layer(rt: &mut Rt, this: Value) -> Option<(Value, Gc<Type>)> {
    let stream = native::get::<Buffered>(&this)?;
    if !stream.initialized.get() || !super::marked_closed(rt, this) {
        return None;
    }
    let (raw, kind) = (stream.raw.get(), stream.kind);
    Some((raw, native_type(rt, kind)))
}

/// Whether `value` is a buffered stream (not a pair).
pub(super) fn is_buffered(value: Value) -> bool {
    native::get::<Buffered>(&value).is_some()
}

/// The raw stream of the buffered stream `value`, if it is one.
pub(super) fn raw_of(value: Value) -> Option<Value> {
    native::get::<Buffered>(&value).map(|stream| stream.raw.get())
}

fn detach(rt: &mut Rt, this: Value) -> PyResult<Value> {
    initialized(rt, this)?;
    // Check reentrancy before invoking a possibly overridden flush.
    drop(enter(rt, &this)?);
    call_method(rt, this, "flush", &[])?;
    initialized(rt, this)?;
    let raw = state(&this).raw.get();
    state(&this).raw.set_immediate(Value::NONE);
    state(&this).detached.set(true);
    state(&this).initialized.set(false);
    Ok(raw)
}

/// A plain IOBase subclass (for example SocketIO) with its inherited closed flag.
/// Recheck the descriptor on each use: a subclass can change its attribute access.
fn raw_base_closed(rt: &mut Rt, raw: Value) -> Option<Value> {
    if !super::base::is_plain(raw) {
        return None;
    }
    let name = Gc::<string::Str>::downcast(rt.name(Name::Closed)).expect("interned name");
    let owner = ty(rt, &super::IO_BASE);
    super::reads_native_closed(rt, raw, name, owner).then(|| {
        Value::from_bool(rt.fields(raw).expect("I/O fields").get(1) == Value::TRUE)
    })
}

fn raw_closed(rt: &mut Rt, raw: Value) -> PyResult<Value> {
    // SAFETY: built-in I/O entry points run with the Rt embedded in a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.is_registered_exact(raw, &super::BYTES_IO) {
        super::memory::bytes_closed(rt, raw)
    } else if vm.is_registered_exact(raw, &super::FILE_IO) {
        super::file::closed(rt, raw)
    } else if let Some(closed) = raw_base_closed(rt, raw) {
        Ok(closed)
    } else {
        attribute::getattr(rt, raw, rt.name(Name::Closed))
    }
}

pub(super) fn stream_closed(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    // SAFETY: same I/O entry-point contract as raw_closed.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.is_registered_exact(stream, &BUFFERED_WRITER)
        || vm.is_registered_exact(stream, &BUFFERED_READER)
        || vm.is_registered_exact(stream, &BUFFERED_RANDOM)
    {
        super::validate_payload::<Buffered>(rt, stream)?;
        closed(rt, stream)
    } else {
        raw_closed(rt, stream)
    }
}

fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    raw_closed(rt, raw)
}

/// An exact buffered writer whose native window can accept TextIOWrapper's bytes.
pub(super) struct PlainWrite<'a> {
    stream: &'a Buffered,
    writer: Value,
    raw: Value,
}

impl PlainWrite<'_> {
    /// Equivalent to write_window for a writer at the end of its window. The preflight
    /// holds only while the GIL stays held and no Python runs.
    pub(super) fn write(self, rt: &mut Rt, data: &[u8]) -> PyResult<()> {
        let s = self.stream;
        if s.buffer.borrow().is_empty() {
            let window = take_window(s.capacity.get())
                .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
            *s.buffer.borrow_mut() = window;
            super::sync_payload::<Buffered>(rt, self.writer)?;
        }
        let capacity = s.capacity.get();
        let mut pos = s.write_end.get().unwrap_or(0);
        let through = data.len() >= capacity;
        if through || data.len() > capacity - pos {
            if pos != 0 {
                super::memory::bytes_write_direct(rt, self.raw, &s.buffer.borrow()[..pos])?;
                advanced(self.writer, pos);
            }
            s.write_start.set(0);
            s.write_end.set(None);
            s.pos.set(0);
            s.raw_pos.set(0);
            pos = 0;
        }
        if through {
            super::memory::bytes_write_direct(rt, self.raw, data)?;
            advanced(self.writer, data.len());
        } else {
            s.buffer.borrow_mut()[pos..pos + data.len()].copy_from_slice(data);
            pos += data.len();
        }
        s.write_end.set(Some(pos));
        s.pos.set(pos);
        s.raw_pos.set(0);
        s.blocking_errno.set(0);
        Ok(())
    }
}

/// Preflights the callback-free subset of BufferedWriter(BytesIO). Existing dictionaries,
/// an exported raw stream, a pending poll, or an unusual window goes through normal I/O.
pub(super) fn plain_write<'a>(
    rt: &Rt,
    writer: &'a Value,
    cached_bytes: Value,
) -> Option<PlainWrite<'a>> {
    let s = native::get::<Buffered>(writer)?;
    let raw = s.raw.get();
    if raw != cached_bytes
        || !s.raw_bytes.get()
        || !s.initialized.get()
        || !s.live.get()
        || !s.lock.is_free()
        || s.read_end.get().is_some()
        || s.write_start.get() != 0
        || s.write_end
            .get()
            .is_some_and(|end| s.raw_pos.get() != 0 || end != s.pos.get())
        || rt.thread().pending_poll() != 0
        || objects::attrs::existing_dict(rt, *writer).is_some()
        || objects::attrs::existing_dict(rt, raw).is_some()
        || !super::memory::bytes_direct_writable(raw)
    {
        return None;
    }
    Some(PlainWrite {
        stream: s,
        writer: *writer,
        raw,
    })
}

/// Checks the exact native writer chain without invoking a raw object's property.
#[inline]
pub(super) fn plain_writer_closed(
    rt: &mut Rt,
    value: Value,
    cached_raw: Value,
) -> Option<PyResult<bool>> {
    let stream = native::get::<Buffered>(&value)?;
    if !stream.initialized.get() {
        return None;
    }
    let raw = stream.raw.get();
    // Text cached this only for an exact BufferedWriter over a BytesIO, or an exact
    // buffered stream over a FileIO (whose `closed` is its descriptor's, as CPython's
    // `fast_closed_checks`). The raw identity must still match: the underlying writer can be
    // reinitialized or detached.
    if !cached_raw.is_none() && raw == cached_raw {
        if stream.raw_bytes.get() {
            return Some(Ok(super::memory::bytes_closed_direct(raw)?));
        }
        if stream.raw_file.get() {
            return Some(Ok(super::file::known_closed(raw)));
        }
    }
    exact_writer_closed(rt, value, raw)
}

/// For an exact, live `BufferedWriter` over an exact `FileIO` that a caller may bypass (no
/// lock held, no pending poll): the raw stream and whether the writer holds no unwritten
/// bytes ([`super::text::write_direct`]). `None` for any other buffer.
#[cfg(unix)]
pub(super) fn direct_raw(rt: &Rt, writer: Value) -> Option<(Value, bool)> {
    // SAFETY: built-in I/O runs on an Rt in a live VmThread.
    if !unsafe { VmThread::from_rt_ref(rt) }.is_registered_exact(writer, &BUFFERED_WRITER) {
        return None;
    }
    let s = native::get::<Buffered>(&writer)?;
    if !s.initialized.get()
        || s.detached.get()
        || !s.live.get()
        || !s.raw_file.get()
        || !s.lock.is_free()
        || rt.thread().pending_poll() != 0
    {
        return None;
    }
    Some((s.raw.get(), s.write_end.get().is_none()))
}

/// [`plain_writer_closed`] of an exact `BufferedWriter` over an exact `BytesIO` or `FileIO`.
#[inline(never)]
fn exact_writer_closed(rt: &mut Rt, value: Value, raw: Value) -> Option<PyResult<bool>> {
    // SAFETY: built-in I/O runs on an Rt in a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm.is_registered_exact(value, &BUFFERED_WRITER) {
        return None;
    }
    if vm.is_registered_exact(raw, &super::BYTES_IO) {
        Some(super::memory::bytes_closed(rt, raw).map(Value::as_bool))
    } else if vm.is_registered_exact(raw, &super::FILE_IO) {
        Some(super::file::closed(rt, raw).map(Value::as_bool))
    } else {
        None
    }
}

fn raw_get(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(state(&this).raw.get())
}

fn name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    getattr(rt, raw, "name")
}

fn mode(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    getattr(rt, raw, "mode")
}

fn readable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    call_method(rt, raw, "readable", &[])
}

fn writable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    call_method(rt, raw, "writable", &[])
}

fn seekable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    call_method(rt, raw, "seekable", &[])
}

fn fileno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    call_method(rt, raw, "fileno", &[])
}

fn isatty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let raw = raw(rt, this)?;
    call_method(rt, raw, "isatty", &[])
}

fn finalizing(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(&this).finalizing.get()))
}

fn set_finalizing(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value =
        value.ok_or_else(|| rt.raise(Exc::TypeError, "can't delete numeric/char attribute"))?;
    if !value.is_bool() {
        return Err(rt.raise(Exc::TypeError, "attribute value type must be bool"));
    }
    state(&this).finalizing.set(value.as_bool());
    Ok(())
}

fn buffered_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // Match CPython's fixed buffered-object header, excluding the GC preheader.
    let buffer = if state(&this).live.get() {
        state(&this).capacity.get()
    } else {
        0
    };
    int::from_i64(rt, 152 + buffer as i64)
}

/// `__getstate__`: buffered objects do not pickle (CPython's `_io__Buffered___getstate__`).
fn buffered_getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        // CPython names the type by `_PyType_Name` (no module).
        format!("cannot pickle '{}' instances", short_type_name(rt, this)),
    ))
}

fn pair_sizeof(rt: &mut Rt, _: Value) -> PyResult<Value> {
    int::from_i64(rt, 48)
}

fn dealloc_warn(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    if state(&this).initialized.get() {
        let raw = state(&this).raw.get();
        if call_method(rt, raw, "_dealloc_warn", &[source]).is_err() {
            rt.clear_exception();
        }
    }
    Ok(Value::NONE)
}

fn buffered_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let type_name = rt.type_name(this).to_string();
    let name_attr = string::from_str(rt, "name")?;
    let name = match attribute::getattr_opt(rt, this, name_attr) {
        Ok(name) => name,
        Err(_) if rt.catch(Exc::ValueError) => None,
        Err(error) => return Err(error),
    };
    let Some(name) = name else {
        return string::from_str(rt, &format!("<{type_name}>"));
    };
    if state(&this).repr_busy.replace(true) {
        return Err(rt.raise(
            Exc::RuntimeError,
            format!("reentrant call inside {type_name}.__repr__"),
        ));
    }
    let result = (|| {
        let name = repr::repr(rt, name)?;
        let name = Gc::<string::Str>::downcast(name)
            .expect("repr is str")
            .to_string();
        string::from_str(rt, &format!("<{type_name} name={name}>"))
    })();
    state(&this).repr_busy.set(false);
    result
}

fn pair_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    native::alloc(
        rt,
        class,
        Pair {
            reader: ValueCell::new(Value::NONE),
            writer: ValueCell::new(Value::NONE),
        },
    )
}

fn pair_initialize(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if !names.is_none() && Gc::<tuple::Tuple>::downcast(names).is_some_and(|t| tuple::len(t) > 0) {
        return Err(rt.raise(
            Exc::TypeError,
            "BufferedRWPair() takes no keyword arguments",
        ));
    }
    let [reader, writer, capacity] = bind(
        rt,
        "BufferedRWPair",
        args,
        names,
        ["reader", "writer", "buffer_size"],
        2,
        3,
    )?;
    let capacity = buffer_size(rt, capacity)?;
    capability(rt, reader, "readable", "File or stream is not readable.")?;
    capability(rt, writer, "writable", "File or stream is not writable.")?;
    let capacity = int::from_i64(rt, capacity as i64)?;
    let reader_class = ty(rt, &BUFFERED_READER).value(rt);
    let reader = call::call(rt, reader_class, &[reader, capacity], Value::NONE)?;
    let writer_class = ty(rt, &BUFFERED_WRITER).value(rt);
    let writer = call::call(rt, writer_class, &[writer, capacity], Value::NONE)?;
    let owner = Gc::<native::Native>::downcast(this).expect("pair owner");
    pair(&this).reader.set(rt, owner, reader);
    pair(&this).writer.set(rt, owner, writer);
    super::mark_open(rt, this);
    Ok(Value::NONE)
}

fn pair_stream(rt: &mut Rt, this: Value, reading: bool) -> PyResult<Value> {
    let stream = if reading {
        pair(&this).reader.get()
    } else {
        pair(&this).writer.get()
    };
    if stream.is_none() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on uninitialized object"));
    }
    Ok(stream)
}

macro_rules! pair_forward {
    ($rust:ident, $method:literal, $reading:literal) => {
        fn $rust(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            let stream = pair_stream(rt, this, $reading)?;
            call_method(rt, stream, $method, args)
        }
    };
}

pair_forward!(pair_read, "read", true);
pair_forward!(pair_read1, "read1", true);
pair_forward!(pair_readinto, "readinto", true);
pair_forward!(pair_readinto1, "readinto1", true);
pair_forward!(pair_peek, "peek", true);
pair_forward!(pair_write, "write", false);

fn pair_flush(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let writer = pair_stream(rt, this, false)?;
    call_method(rt, writer, "flush", &[])
}

fn pair_readable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let reader = pair_stream(rt, this, true)?;
    call_method(rt, reader, "readable", &[])
}

fn pair_writable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let writer = pair_stream(rt, this, false)?;
    call_method(rt, writer, "writable", &[])
}

fn pair_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let writer = pair_stream(rt, this, false);
    let result = writer.and_then(|writer| call_method(rt, writer, "close", &[]));
    let earlier = if result.is_err() {
        rt.take_exception()
    } else {
        Value::NONE
    };
    let reader = pair_stream(rt, this, true);
    let result = reader.and_then(|reader| call_method(rt, reader, "close", &[]));
    super::mark_closed(rt, this);
    chain_close_result(rt, earlier, result)
}

fn pair_finalize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let automatic = objects::object_of(this).is_some_and(|object| {
        // SAFETY: the validated Pair receiver is live throughout this native
        // call; inspecting its non-moving header neither allocates nor calls Python.
        unsafe { object.as_ref() }
            .flags()
            .contains(abi::GcFlags::FINALIZED)
    });
    if !automatic {
        // Delegate to IOBase's close-like body: writer first, no resource
        // warning for the Pair itself, and partial initialization is harmless.
        return super::finalize_stream(rt, this);
    }
    // Unlike close(), automatic pair teardown finalizes the reader first. Each
    // inner wrapper owns its warning source and flush/close sequence.
    let reader = pair(&this).reader.get();
    let writer = pair(&this).writer.get();
    if !reader.is_none() {
        super::finalize_stream(rt, reader)?;
    }
    if !writer.is_none() {
        super::finalize_stream(rt, writer)?;
    }
    Ok(Value::NONE)
}

fn pair_closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let writer = pair(&this).writer.get();
    if writer.is_none() {
        return Err(rt.raise(
            Exc::RuntimeError,
            "the BufferedRWPair object is being garbage-collected",
        ));
    }
    getattr(rt, writer, "closed")
}

fn pair_isatty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let writer = pair_stream(rt, this, false)?;
    let result = call_method(rt, writer, "isatty", &[])?;
    if result != Value::FALSE {
        return Ok(result);
    }
    let reader = pair_stream(rt, this, true)?;
    call_method(rt, reader, "isatty", &[])
}

macro_rules! buffered_methods {
    ($($extra:expr),* $(,)?) => {
        &[
            MethodDef::method("__init__", io_keywords!(Buffered, initialize)),
            MethodDef::method("__repr__", io_noargs!(Buffered, buffered_repr)),
            MethodDef::method("__sizeof__", io_noargs!(Buffered, buffered_sizeof)),
            MethodDef::method("__getstate__", io_noargs!(Buffered, buffered_getstate)),
            MethodDef::getter("raw", io_get!(Buffered, raw_get)),
            MethodDef::getter("closed", io_get!(Buffered, closed)),
            MethodDef::getter("name", io_get!(Buffered, name)),
            MethodDef::getter("mode", io_get!(Buffered, mode)),
            MethodDef::getset("_finalizing", io_get!(Buffered, finalizing), io_set!(Buffered, set_finalizing)),
            MethodDef::method("_dealloc_warn", io_onearg!(Buffered, dealloc_warn)),
            MethodDef::method("flush", io_noargs!(Buffered, flush)),
            MethodDef::method("close", io_noargs!(Buffered, close)),
            MethodDef::method("detach", io_noargs!(Buffered, detach)),
            MethodDef::method("seekable", io_noargs!(Buffered, seekable)),
            MethodDef::method("tell", io_noargs!(Buffered, tell)),
            MethodDef::method("seek", io_positional!(Buffered, 1, 2, seek)),
            MethodDef::method("truncate", io_positional!(Buffered, 0, 1, truncate)),
            MethodDef::method("fileno", io_noargs!(Buffered, fileno)),
            MethodDef::method("isatty", io_noargs!(Buffered, isatty)),
            $($extra,)*
        ]
    };
}

// Payload allocators: CPython's buffered classes inherit `object.__new__`
// (`typeops::set_native_allocator`).
static READER_ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(reader_new));
static WRITER_ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(writer_new));
static RANDOM_ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(random_new));
static PAIR_ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(pair_new));

// The hot methods' entries try a window-only fast path before the payload-checked general
// path (`checked`, what the `io_*` wrappers do).
const READ: NativeFn = NativeFn::Positional {
    min: 0,
    max: 1,
    f: read_entry,
};
const READLINE: NativeFn = NativeFn::Positional {
    min: 0,
    max: 1,
    f: readline_entry,
};

fn trace_window(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    read: fn(&mut Rt, Value, &[Value]) -> Option<PyResult<Value>>,
) -> Option<PyResult<Value>> {
    if !names.is_none() || args.len() > 1 {
        return None;
    }
    read(rt, this, args)
}

/// Classify an empty or user-defined window before committing a trace to the leaf.
fn probe_read_window(rt: &mut Rt, this: Value) -> Option<usize> {
    let s = native::get::<Buffered>(&this)?;
    if !s.initialized.get() || !s.lock.is_free() {
        return None;
    }
    let (_, available) = ahead_span(s)?;
    window_closed_is_plain(rt, s).then_some(available)
}

static READER_METHODS: &[MethodDef] = buffered_methods!(
    MethodDef::method("readable", io_noargs!(Buffered, readable)),
    MethodDef::method("read", READ)
        .with_trace(|rt, this, args, names| trace_window(rt, this, args, names, read_from_window))
        .with_probe(|rt, this, args, names| {
            let &[n] = args else {
                return false;
            };
            names.is_none()
                && n.is_int()
                && usize::try_from(n.as_int()).is_ok_and(|n| {
                    probe_read_window(rt, this).is_some_and(|available| n <= available)
                })
        }),
    MethodDef::method("read1", io_positional!(Buffered, 0, 1, read1))
        .with_trace(|rt, this, args, names| trace_window(rt, this, args, names, read1_from_window))
        .with_probe(|rt, this, args, names| {
            names.is_none()
                && (args.is_empty() || matches!(args, [n] if n.is_int()))
                && probe_read_window(rt, this).is_some()
        }),
    MethodDef::method("peek", io_positional!(Buffered, 0, 1, peek)),
    MethodDef::method("readline", READLINE)
        .with_trace(|rt, this, args, names| trace_window(rt, this, args, names, readline_from_window))
        .with_probe(|rt, this, args, names| {
            names.is_none()
                && (args.is_empty() || matches!(args, [n] if n.is_int() || n.is_none()))
                && probe_read_window(rt, this).is_some()
        }),
    MethodDef::method("__next__", NativeFn::NoArgs(next_entry)),
    MethodDef::method("readinto", NativeFn::OneArg(readinto_entry)),
    MethodDef::method("readinto1", NativeFn::OneArg(readinto1_entry)),
);

static WRITER_METHODS: &[MethodDef] = buffered_methods!(
    MethodDef::method("writable", io_noargs!(Buffered, writable)),
    MethodDef::method("write", NativeFn::OneArg(write_entry)),
);

static RANDOM_METHODS: &[MethodDef] = buffered_methods!(
    MethodDef::method("readable", io_noargs!(Buffered, readable)),
    MethodDef::method("writable", io_noargs!(Buffered, writable)),
    MethodDef::method("read", READ),
    MethodDef::method("read1", io_positional!(Buffered, 0, 1, read1)),
    MethodDef::method("peek", io_positional!(Buffered, 0, 1, peek)),
    MethodDef::method("readline", READLINE),
    MethodDef::method("__next__", NativeFn::NoArgs(next_entry)),
    MethodDef::method("readinto", NativeFn::OneArg(readinto_entry)),
    MethodDef::method("readinto1", NativeFn::OneArg(readinto1_entry)),
    MethodDef::method("write", NativeFn::OneArg(write_entry)),
);

static PAIR_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", io_keywords!(Pair, pair_initialize)),
    MethodDef::method("__del__", io_noargs!(Pair, pair_finalize)),
    MethodDef::method("__sizeof__", io_noargs!(Pair, pair_sizeof)),
    MethodDef::method(
        "read",
        io_positional!(Pair, 0, NativeFn::VARARGS, pair_read),
    ),
    MethodDef::method(
        "read1",
        io_positional!(Pair, 0, NativeFn::VARARGS, pair_read1),
    ),
    MethodDef::method(
        "peek",
        io_positional!(Pair, 0, NativeFn::VARARGS, pair_peek),
    ),
    MethodDef::method(
        "readinto",
        io_positional!(Pair, 0, NativeFn::VARARGS, pair_readinto),
    ),
    MethodDef::method(
        "readinto1",
        io_positional!(Pair, 0, NativeFn::VARARGS, pair_readinto1),
    ),
    MethodDef::method(
        "write",
        io_positional!(Pair, 0, NativeFn::VARARGS, pair_write),
    ),
    MethodDef::method("flush", io_noargs!(Pair, pair_flush)),
    MethodDef::method("readable", io_noargs!(Pair, pair_readable)),
    MethodDef::method("writable", io_noargs!(Pair, pair_writable)),
    MethodDef::method("close", io_noargs!(Pair, pair_close)),
    MethodDef::method("isatty", io_noargs!(Pair, pair_isatty)),
    MethodDef::getter("closed", io_get!(Pair, pair_closed)),
];

/// Registers the four buffered stream types, without creating an `_io` module.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&BUFFERED_WINDOW).is_none() {
        let window = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "_BufferedWindow",
                module: "_io",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: LENT_METHODS,
            },
            &[],
        )?;
        window.buffer.set(Some(&LENT_PROCS));
        vm.register_type(&BUFFERED_WINDOW, window);
    }
    let base = ty(&mut vm.rt, &BUFFERED_IO_BASE);
    for (key, name, methods, allocator) in [
        (
            &BUFFERED_READER,
            "BufferedReader",
            READER_METHODS,
            &READER_ALLOCATOR,
        ),
        (
            &BUFFERED_WRITER,
            "BufferedWriter",
            WRITER_METHODS,
            &WRITER_ALLOCATOR,
        ),
        (
            &BUFFERED_RANDOM,
            "BufferedRandom",
            RANDOM_METHODS,
            &RANDOM_ALLOCATOR,
        ),
        (
            &BUFFERED_RW_PAIR,
            "BufferedRWPair",
            PAIR_METHODS,
            &PAIR_ALLOCATOR,
        ),
    ] {
        if vm.registered_type(key).is_some() {
            continue;
        }
        let class = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "_io",
                doc: Some("Buffered binary stream wrapping a raw I/O object."),
                layout: super::layout(),
                flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
                methods,
            },
            &[base],
        )?;
        if core::ptr::eq(key, &BUFFERED_READER) || core::ptr::eq(key, &BUFFERED_RANDOM) {
            class.iternext_fast.set(Some(next_in_window));
        }
        typeops::set_native_allocator(&mut vm.rt, class, allocator)?;
        vm.register_type(key, class);
    }
    Ok(())
}
