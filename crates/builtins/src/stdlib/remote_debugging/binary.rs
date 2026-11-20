//! `_remote_debugging.BinaryWriter`, `BinaryReader` and `zstd_available`: CPython 3.15's
//! binary profile format (`Modules/_remote_debugging/binary_io*.c`), file for file.

mod format;
mod reader;
mod writer;
mod zstd;

use core::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::rc::Rc;

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, attribute, call, dict,
    int, intern, list, native, number, object_of, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};
use format::{Failure, NO_LOCATION};
use reader::Reader;
use writer::{RawFrame, State, Writer};

/// Registry identity of `_remote_debugging.BinaryWriter`.
static WRITER_TYPE: TypeKey = TypeKey::new("_remote_debugging.BinaryWriter");
/// Registry identity of `_remote_debugging.BinaryReader`.
static READER_TYPE: TypeKey = TypeKey::new("_remote_debugging.BinaryReader");

/// `PROGRESS_CALLBACK_INTERVAL`.
const PROGRESS_INTERVAL: u64 = 1000;
/// `MAX_RLE_BATCH_SAMPLES`: timestamps passed to one `collect` call.
const MAX_RLE_BATCH: usize = 8192;

const INIT_DOC: &str = "__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See \
                        help(type(self)) for accurate signature.";

// ---------------------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------------------

/// A clinic `unsigned_long_long` parameter.
fn clinic_u64(rt: &mut Rt, value: Value) -> PyResult<u64> {
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    int::small(value)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large for C unsigned long long",
            )
        })
}

/// `PyLong_AsUnsignedLongLong`: ints only.
fn long_u64(rt: &mut Rt, value: Value) -> PyResult<u64> {
    if !(value.is_int_or_bool()
        || value.is_bigint()
        || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS))
    {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    }
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    int::small(value)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "int too big to convert"))
}

/// `PyLong_AsLong`.
fn as_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

/// `PYLONG_TO_INT32_OR_DEFAULT`: a location field, -1 when it is no int.
fn location_field(rt: &mut Rt, location: Value, index: usize) -> i32 {
    let Some(item) = Gc::<tuple::Tuple>::downcast(location).and_then(|t| tuple::item_at(t, index))
    else {
        return NO_LOCATION;
    };
    if let Ok(number) = as_long(rt, item) {
        number as i32
    } else {
        rt.clear_exception();
        NO_LOCATION
    }
}

/// `PyUnicode_AsUTF8AndSize`.
fn utf8(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(Exc::TypeError, "bad argument type for built-in operation"));
    };
    let mut output = Vec::new();
    match string::utf8_into(text, &mut output) {
        Some(Ok(())) => Ok(output),
        Some(Err(_)) => Err(rt.raise(Exc::MemoryError, "")),
        None => string::encode(rt, text, Value::MISSING, Value::MISSING),
    }
}

/// Item `index` of a struct sequence (`PyStructSequence_GET_ITEM`).
fn field(rt: &mut Rt, value: Value, index: usize) -> PyResult<Value> {
    Gc::<tuple::Tuple>::downcast(value)
        .and_then(|items| tuple::item_at(items, index))
        .ok_or_else(|| {
            rt.raise(
                Exc::TypeError,
                format!(
                    "expected a struct sequence of at least {} fields, not {}",
                    index + 1,
                    rt.type_name(value)
                ),
            )
        })
}

/// A list argument (`PyList_GET_SIZE`).
fn list_of(rt: &mut Rt, value: Value, what: &str) -> PyResult<Gc<list::List>> {
    Gc::<list::List>::downcast(value)
        .ok_or_else(|| rt.raise(Exc::TypeError, format!("{what} must be a list")))
}

/// Item `index` of a list read as it was sized.
fn item(rt: &mut Rt, items: Gc<list::List>, index: usize) -> PyResult<Value> {
    list::item_at(items, index)
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "list changed size during iteration"))
}

fn uint(rt: &mut Rt, value: u64) -> PyResult<Value> {
    int::from_i128(rt, i128::from(value))
}

const fn optional_float(present: bool, value: f64) -> Value {
    if present {
        Value::from_f64(value)
    } else {
        Value::NONE
    }
}

fn optional_int(rt: &mut Rt, value: i32) -> PyResult<Value> {
    if value < 0 {
        Ok(Value::NONE)
    } else {
        int::from_i64(rt, i64::from(value))
    }
}

fn set(rt: &mut Rt, table: Gc<dict::Dict>, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, name)?;
    dict::setitem(rt, table, key, value)
}

/// A dict of counters, in order.
fn counters(rt: &mut Rt, entries: &[(&'static str, u64)]) -> PyResult<Gc<dict::Dict>> {
    let result = dict::new(rt)?;
    let table = Gc::<dict::Dict>::downcast(result).expect("a new dict");
    for &(name, value) in entries {
        let value = uint(rt, value)?;
        set(rt, table, name, value)?;
    }
    Ok(table)
}

/// `Py_fopen(path, mode)`: audits `open`, encodes the path and opens it.
fn open_file(rt: &mut Rt, path: Value, write: bool) -> PyResult<File> {
    let mode = string::from_str(rt, if write { "wb" } else { "rb" })?;
    let flags = int::from_i64(rt, 0)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, "open", &[path, mode, flags])?;
    let encoded = super::fs_encode(rt, path)?;
    let name = OsStr::from_bytes(&encoded);
    let opened = if write {
        File::create(name)
    } else {
        File::open(name)
    };
    opened.map_err(|error| {
        let errno = error.raw_os_error().unwrap_or(libc::EIO);
        crate::stdlib::posix::fd::raise_errno(rt, errno, path)
    })
}

fn new_type(class: Value) -> Gc<Type> {
    Gc::<Type>::downcast(class).expect("__new__ receives its class")
}

// ---------------------------------------------------------------------------------------
// BinaryWriter
// ---------------------------------------------------------------------------------------

/// `BinaryWriterObject`.
struct WriterObject {
    /// The writer; `None` before `__init__` and once finalized or closed.
    writer: RefCell<Option<Writer>>,
    /// `total_samples` after finalizing.
    cached_total: Cell<u64>,
}

// SAFETY: the payload holds no Python values; dropping it closes the file.
unsafe impl native::NativeObject for WriterObject {}

fn writer_object(value: &Value) -> &WriterObject {
    native::get::<WriterObject>(value).expect("method descriptor validates the receiver")
}

/// Runs `operation` on the open writer; "Writer is closed" otherwise.
fn with_writer<R>(
    rt: &mut Rt,
    this: Value,
    operation: impl FnOnce(&mut Writer) -> Result<R, Failure>,
) -> PyResult<R> {
    let result = writer_object(&this)
        .writer
        .borrow_mut()
        .as_mut()
        .map(operation);
    match result {
        Some(Ok(value)) => Ok(value),
        Some(Err(failure)) => Err(failure.raise(rt)),
        None => Err(rt.raise(Exc::ValueError, "Writer is closed")),
    }
}

fn writer_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let object = WriterObject {
        writer: RefCell::new(None),
        cached_total: Cell::new(0),
    };
    native::alloc(rt, new_type(class), object)
}

static WRITER_INIT: Signature = Signature {
    name: "BinaryWriter",
    qualified: "_remote_debugging.BinaryWriter",
    params: &[
        "filename",
        "sample_interval_us",
        "start_time_us",
        "compression",
        "mode",
        "capture_features",
    ],
    positional_only: 0,
    positional: 3,
    required: 3,
};

/// `BinaryWriter.__init__(filename, sample_interval_us, start_time_us, *, compression=0,
/// mode=-1, capture_features=-1)`.
fn writer_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [filename, interval, start, compression, mode, features] =
        clinic::bind(rt, &WRITER_INIT, args, names)?;
    let interval = clinic_u64(rt, interval)?;
    let start = clinic_u64(rt, start)?;
    let compression = clinic::c_int(rt, compression, 0)?;
    let mode = clinic::c_int(rt, mode, -1)?;
    let features = clinic::c_int(rt, features, -1)?;
    if !(-1..=format::MODE_EXCEPTION).contains(&mode) {
        return Err(rt.raise(Exc::ValueError, "invalid profiling mode"));
    }
    if !(-1..=format::FEATURE_MASK as i32).contains(&features) {
        return Err(rt.raise(Exc::ValueError, "invalid capture features"));
    }
    let previous = writer_object(&this).writer.borrow_mut().take();
    drop(previous);
    let mut writer = Writer::new(interval, compression, start, mode, features)
        .map_err(|failure| failure.raise(rt))?;
    let file = open_file(rt, filename, true)?;
    writer.start(file).map_err(|failure| failure.raise(rt))?;
    *writer_object(&this).writer.borrow_mut() = Some(writer);
    Ok(Value::NONE)
}

static WRITE_SAMPLE: Signature = Signature {
    name: "write_sample",
    qualified: "_remote_debugging.BinaryWriter.write_sample",
    params: &["stack_frames", "timestamp_us"],
    positional_only: 0,
    positional: 2,
    required: 2,
};

/// `BinaryWriter.write_sample(stack_frames, timestamp_us)`.
fn write_sample(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [frames, timestamp] = clinic::bind(rt, &WRITE_SAMPLE, args, names)?;
    let timestamp = clinic_u64(rt, timestamp)?;
    with_writer(rt, this, |writer| {
        if writer.state == State::Broken {
            return Err(Failure::Value("Writer is broken".to_owned()));
        }
        writer.state = State::Open;
        Ok(())
    })?;
    if let Err(error) = write_interpreters(rt, this, frames, timestamp) {
        if let Some(writer) = writer_object(&this).writer.borrow_mut().as_mut()
            && writer.state != State::LimitReached
        {
            writer.state = State::Broken;
        }
        return Err(error);
    }
    Ok(Value::NONE)
}

/// `binary_writer_write_sample`.
fn write_interpreters(rt: &mut Rt, this: Value, frames: Value, timestamp: u64) -> PyResult<()> {
    let interpreters = list_of(rt, frames, "stack_frames")?;
    for index in 0..list::len(interpreters) {
        let info = item(rt, interpreters, index)?;
        let id = field(rt, info, 0)?;
        let threads = field(rt, info, 1)?;
        let id = long_u64(rt, id)?;
        let Ok(interpreter) = u32::try_from(id) else {
            return with_writer(rt, this, |writer| {
                writer.state = State::LimitReached;
                Err(Failure::Overflow(format!(
                    "interpreter_id {id} exceeds maximum value {}",
                    u32::MAX
                )))
            });
        };
        let threads = list_of(rt, threads, "threads")?;
        for index in 0..list::len(threads) {
            let thread = item(rt, threads, index)?;
            write_thread(rt, this, thread, interpreter, timestamp)?;
        }
    }
    Ok(())
}

/// `process_thread_sample`.
fn write_thread(
    rt: &mut Rt,
    this: Value,
    info: Value,
    interpreter: u32,
    timestamp: u64,
) -> PyResult<()> {
    with_writer(rt, this, Writer::check_sample_limit)?;
    let thread_id = field(rt, info, 0)?;
    let status = field(rt, info, 1)?;
    let frames = field(rt, info, 2)?;
    let thread_id = long_u64(rt, thread_id)?;
    let status = as_long(rt, status)? as u8;
    with_writer(rt, this, |writer| {
        writer.thread_entry(thread_id, interpreter)
    })?;
    let stack = build_stack(rt, this, frames)?;
    with_writer(rt, this, |writer| {
        let thread = writer.thread_entry(thread_id, interpreter)?;
        writer.add_sample(thread, timestamp, status, &stack)
    })
}

/// `build_frame_stack`: the interned frames of a sample, innermost first.
fn build_stack(rt: &mut Rt, this: Value, frames: Value) -> PyResult<Vec<u32>> {
    let frames = list_of(rt, frames, "frame_info")?;
    let depth = list::len(frames).min(format::MAX_STACK_DEPTH);
    let mut stack = Vec::with_capacity(depth);
    for index in 0..depth {
        let info = item(rt, frames, index)?;
        let filename = field(rt, info, 0)?;
        let location = field(rt, info, 1)?;
        let funcname = field(rt, info, 2)?;
        let opcode = field(rt, info, 3)?;
        let mut frame = RawFrame {
            filename: Vec::new(),
            funcname: Vec::new(),
            lineno: NO_LOCATION,
            end_lineno: NO_LOCATION,
            column: NO_LOCATION,
            end_column: NO_LOCATION,
            opcode: format::OPCODE_NONE,
        };
        if !location.is_none() {
            frame.lineno = location_field(rt, location, 0);
            frame.end_lineno = location_field(rt, location, 1);
            frame.column = location_field(rt, location, 2);
            frame.end_column = location_field(rt, location, 3);
        }
        if !opcode.is_none() {
            match as_long(rt, opcode) {
                Ok(number) if (0..=format::MAX_REAL_OPCODE).contains(&number) => {
                    frame.opcode = number as u8;
                }
                Ok(_) => {}
                Err(_) => rt.clear_exception(),
            }
        }
        frame.filename = utf8(rt, filename)?;
        frame.funcname = utf8(rt, funcname)?;
        stack.push(with_writer(rt, this, |writer| writer.intern(&frame))?);
    }
    Ok(stack)
}

static SET_STATS: Signature = Signature {
    name: "set_stats",
    qualified: "_remote_debugging.BinaryWriter.set_stats",
    params: &[
        "duration_sec",
        "sample_rate",
        "error_rate",
        "missed_samples",
    ],
    positional_only: 0,
    positional: 4,
    required: 2,
};

/// `BinaryWriter.set_stats(duration_sec, sample_rate, error_rate=None, missed_samples=None)`.
fn set_stats(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [duration, rate, error_rate, missed] = clinic::bind(rt, &SET_STATS, args, names)?;
    let duration = number::as_f64(rt, duration)?;
    let sample_rate = number::as_f64(rt, rate)?;
    with_writer(rt, this, |_| Ok(()))?;
    let mut present = 0;
    let mut error_value = 0.0;
    let mut missed_value = 0.0;
    if !error_rate.is_missing() && !error_rate.is_none() {
        error_value = number::as_f64(rt, error_rate)?;
        present |= format::STATS_HAS_ERROR_RATE;
    }
    if !missed.is_missing() && !missed.is_none() {
        missed_value = number::as_f64(rt, missed)?;
        present |= format::STATS_HAS_MISSED;
    }
    let invalid = |message: &str| Err(Failure::Value(message.to_owned()));
    with_writer(rt, this, |writer| {
        if !duration.is_finite() || duration < 0.0 {
            return invalid("duration must be a finite non-negative value");
        }
        if !sample_rate.is_finite() || sample_rate < 0.0 {
            return invalid("sample rate must be a finite non-negative value");
        }
        if present & format::STATS_HAS_ERROR_RATE != 0
            && (!error_value.is_finite() || error_value < 0.0)
        {
            return invalid("error rate must be a finite non-negative value");
        }
        if present & format::STATS_HAS_MISSED != 0 && !missed_value.is_finite() {
            return invalid("missed samples must be a finite value");
        }
        writer.profile_stats = Some(writer::ProfileStats {
            duration,
            sample_rate,
            error_rate: error_value,
            missed_samples: missed_value,
            present,
        });
        Ok(())
    })?;
    Ok(Value::NONE)
}

/// `binary_writer_finalize_and_cache`: finalizes, caches the sample count and drops the
/// writer.
fn finalize_and_cache(rt: &mut Rt, this: Value) -> PyResult<()> {
    let total = with_writer(rt, this, |writer| {
        if writer.state == State::Broken {
            return Err(Failure::Value("Writer is broken".to_owned()));
        }
        writer
            .finalize()
            .inspect_err(|_| writer.state = State::Broken)?;
        Ok(writer.total_samples)
    })?;
    let state = writer_object(&this);
    state.cached_total.set(total);
    let finished = state.writer.borrow_mut().take();
    drop(finished);
    Ok(())
}

/// `BinaryWriter.finalize()`.
fn finalize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if writer_object(&this).writer.borrow().is_none() {
        return Err(rt.raise(Exc::ValueError, "Writer is already closed"));
    }
    finalize_and_cache(rt, this)?;
    Ok(Value::NONE)
}

/// `BinaryWriter.close()`: drops the writer without finalizing.
fn writer_close(_: &mut Rt, this: Value) -> PyResult<Value> {
    let writer = writer_object(&this).writer.borrow_mut().take();
    drop(writer);
    Ok(Value::NONE)
}

const fn enter(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

static EXIT: Signature = Signature {
    name: "__exit__",
    qualified: "__exit__",
    params: &["exc_type", "exc_val", "exc_tb"],
    positional_only: 0,
    positional: 3,
    required: 0,
};

/// `BinaryWriter.__exit__(exc_type=None, exc_val=None, exc_tb=None)`: finalizes unless the
/// writer is broken.
fn writer_exit(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [_, _, _] = clinic::bind(rt, &EXIT, args, names)?;
    let broken = writer_object(&this)
        .writer
        .borrow()
        .as_ref()
        .map(|writer| writer.state == State::Broken);
    let Some(broken) = broken else {
        return Ok(Value::FALSE);
    };
    if !broken && let Err(error) = finalize_and_cache(rt, this) {
        let writer = writer_object(&this).writer.borrow_mut().take();
        drop(writer);
        return Err(error);
    }
    let writer = writer_object(&this).writer.borrow_mut().take();
    drop(writer);
    Ok(Value::FALSE)
}

/// `binary_writer_get_stats`.
fn writer_stats(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (stats, total) = with_writer(rt, this, |writer| Ok((writer.stats, writer.total_samples)))?;
    let records =
        stats.repeat_records + stats.full_records + stats.suffix_records + stats.pop_push_records;
    let potential = stats.total_frames_written + stats.frames_saved;
    let ratio = if potential > 0 {
        stats.frames_saved as f64 / potential as f64 * 100.0
    } else {
        0.0
    };
    let table = counters(
        rt,
        &[
            ("repeat_records", stats.repeat_records),
            ("repeat_samples", stats.repeat_samples),
            ("full_records", stats.full_records),
            ("suffix_records", stats.suffix_records),
            ("pop_push_records", stats.pop_push_records),
            ("total_records", records),
            ("total_samples", total),
            ("total_frames_written", stats.total_frames_written),
            ("frames_saved", stats.frames_saved),
            ("bytes_written", stats.bytes_written),
        ],
    )?;
    set(rt, table, "frame_compression_pct", Value::from_f64(ratio))?;
    Ok(table.value(rt))
}

fn total_samples(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = writer_object(&this);
    let total = state
        .writer
        .borrow()
        .as_ref()
        .map_or_else(|| state.cached_total.get(), |writer| writer.total_samples);
    uint(rt, total)
}

fn limit_reached(_: &mut Rt, this: Value) -> PyResult<Value> {
    let reached = writer_object(&this)
        .writer
        .borrow()
        .as_ref()
        .is_some_and(|writer| writer.state == State::LimitReached);
    Ok(Value::from_bool(reached))
}

static WRITER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(writer_new)),
    MethodDef::method("__init__", NativeFn::Keywords(writer_init)).with_doc(INIT_DOC),
    MethodDef::method("write_sample", NativeFn::Keywords(write_sample)).with_doc(
        "write_sample($self, /, stack_frames, timestamp_us)\n--\n\nWrite a sample to the \
         binary file.\n\nArguments:\n    stack_frames: List of InterpreterInfo objects\n    \
         timestamp_us: Current timestamp in microseconds (from\n        time.monotonic() * \
         1e6)",
    ),
    MethodDef::method("set_stats", NativeFn::Keywords(set_stats)).with_doc(
        "set_stats($self, /, duration_sec, sample_rate, error_rate=None,\n          \
         missed_samples=None)\n--\n\nStore measured profile statistics in the binary file.",
    ),
    MethodDef::method("finalize", NativeFn::NoArgs(finalize)).with_doc(
        "finalize($self, /)\n--\n\nFinalize and close the binary file.\n\nWrites \
         string/frame tables, footer, and updates header.",
    ),
    MethodDef::method("close", NativeFn::NoArgs(writer_close))
        .with_doc("close($self, /)\n--\n\nClose the writer without finalizing (discards data)."),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter))
        .with_doc("__enter__($self, /)\n--\n\nEnter context manager."),
    MethodDef::method("__exit__", NativeFn::Keywords(writer_exit)).with_doc(
        "__exit__($self, /, exc_type=None, exc_val=None, exc_tb=None)\n--\n\nExit context \
         manager, finalizing the file.",
    ),
    MethodDef::method("get_stats", NativeFn::NoArgs(writer_stats)).with_doc(
        "get_stats($self, /)\n--\n\nGet encoding statistics for the writer.\n\nReturns a dict \
         with encoding statistics including\nrepeat/full/suffix/pop-push record counts, frames \
         written/saved, and\ncompression ratio.",
    ),
    MethodDef::getter("total_samples", total_samples).with_doc("Total samples written"),
    MethodDef::getter("limit_reached", limit_reached)
        .with_doc("A format limit was reached; the collected samples can still be finalized"),
];

// ---------------------------------------------------------------------------------------
// BinaryReader
// ---------------------------------------------------------------------------------------

/// `BinaryReaderObject`.
struct ReaderObject {
    /// The open file; `None` before `__init__` and once closed.
    reader: RefCell<Option<Rc<Reader>>>,
    /// The string table: a list of `str`, or `None`.
    strings: Cell<Value>,
}

// SAFETY: `trace` reports the string table; dropping the payload unmaps the file.
unsafe impl native::NativeObject for ReaderObject {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.strings.get());
    }
}

fn reader_object(value: &Value) -> &ReaderObject {
    native::get::<ReaderObject>(value).expect("method descriptor validates the receiver")
}

/// The open reader and its string table; "Reader is closed" otherwise.
fn open_reader(rt: &mut Rt, this: Value) -> PyResult<(Rc<Reader>, Value)> {
    let state = reader_object(&this);
    let reader = state.reader.borrow().clone();
    reader
        .map(|reader| (reader, state.strings.get()))
        .ok_or_else(|| rt.raise(Exc::ValueError, "Reader is closed"))
}

fn reader_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let object = ReaderObject {
        reader: RefCell::new(None),
        strings: Cell::new(Value::NONE),
    };
    native::alloc(rt, new_type(class), object)
}

static READER_INIT: Signature = Signature {
    name: "BinaryReader",
    qualified: "_remote_debugging.BinaryReader",
    params: &["filename"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `BinaryReader.__init__(filename)` (`binary_reader_open`).
fn reader_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [filename] = clinic::bind(rt, &READER_INIT, args, names)?;
    reader_close(rt, this)?;
    let file = open_file(rt, filename, false)?;
    let reader = Reader::open(&file).map_err(|failure| failure.raise(rt))?;
    drop(file);
    let strings = list::from_slice(rt, &[])?;
    let table = Gc::<list::List>::downcast(strings).expect("a new list");
    let texts = reader.strings().map_err(|failure| failure.raise(rt))?;
    for text in texts {
        let value = string::from_str(rt, &String::from_utf8_lossy(text))?;
        list::append(rt, table, value)?;
    }
    rt.barrier_object(object_of(this).expect("a reader object"));
    let state = reader_object(&this);
    state.strings.set(strings);
    *state.reader.borrow_mut() = Some(Rc::new(reader));
    Ok(Value::NONE)
}

/// What one replay reads and calls.
struct Replay {
    reader: Rc<Reader>,
    strings: Gc<list::List>,
    collector: Value,
    progress: Value,
}

static REPLAY: Signature = Signature {
    name: "replay",
    qualified: "_remote_debugging.BinaryReader.replay",
    params: &["collector", "progress_callback"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `BinaryReader.replay(collector, progress_callback=None)` (`binary_reader_replay`).
fn replay(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [collector, progress] = clinic::bind(rt, &REPLAY, args, names)?;
    let (reader, strings) = open_reader(rt, this)?;
    let name = intern::intern_static(rt, "collect")?;
    if attribute::getattr_opt(rt, collector, name)?.is_none() {
        return Err(rt.raise(Exc::TypeError, "Collector must have a collect() method"));
    }
    let replay = Replay {
        reader,
        strings: Gc::<list::List>::downcast(strings).expect("the string table"),
        collector,
        progress: if progress.is_missing() {
            Value::NONE
        } else {
            progress
        },
    };
    let total = replay.reader.sample_count;
    report_progress(rt, &replay, 0)?;
    let size = replay.reader.samples().len();
    let mut offset = 0;
    let mut replayed = 0u64;
    while offset < size {
        if size - offset < format::SAMPLE_HEADER_SIZE {
            return Err(rt.raise(
                Exc::ValueError,
                format!("Truncated sample data: {} trailing bytes", size - offset),
            ));
        }
        let (thread_id, interpreter) = replay.reader.sample_ids(offset);
        offset += 12;
        let thread = replay
            .reader
            .thread_state(thread_id, interpreter)
            .map_err(|failure| failure.raise(rt))?;
        let encoding = replay.reader.samples()[offset];
        offset += 1;
        let ids = (thread, thread_id, interpreter);
        match encoding {
            format::STACK_REPEAT => replay_repeat(rt, &replay, ids, &mut offset, &mut replayed)?,
            format::STACK_FULL | format::STACK_SUFFIX | format::STACK_POP_PUSH => {
                replay_stack(rt, &replay, ids, encoding, &mut offset)?;
                if replayed == isize::MAX as u64 {
                    return Err(rt.raise(
                        Exc::OverflowError,
                        "Sample count exceeds Py_ssize_t maximum",
                    ));
                }
                replayed += 1;
                replay.reader.count(|stats| stats.total_samples += 1);
            }
            _ => {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("Unknown stack encoding: {encoding}"),
                ));
            }
        }
        if replayed.is_multiple_of(PROGRESS_INTERVAL) {
            report_progress(rt, &replay, replayed)?;
        }
    }
    if replayed != total {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "Sample count mismatch: header declares {total} samples but replay decoded \
                 {replayed}"
            ),
        ));
    }
    report_progress(rt, &replay, replayed)?;
    uint(rt, replayed)
}

/// `invoke_progress_callback`.
fn report_progress(rt: &mut Rt, replay: &Replay, current: u64) -> PyResult<()> {
    if replay.progress.is_none() {
        return Ok(());
    }
    let current = uint(rt, current)?;
    let total = uint(rt, replay.reader.sample_count)?;
    call::call(rt, replay.progress, &[current, total], Value::NONE)?;
    Ok(())
}

fn malformed(rt: &mut Rt, message: &'static str) -> Raised {
    rt.raise(Exc::ValueError, message)
}

/// A `STACK_REPEAT` record: its samples, batched by status into `collect` calls.
fn replay_repeat(
    rt: &mut Rt,
    replay: &Replay,
    (thread, thread_id, interpreter): (usize, u64, u32),
    offset: &mut usize,
    replayed: &mut u64,
) -> PyResult<()> {
    let reader = &*replay.reader;
    let data = reader.samples();
    let size = data.len();
    let count = format::varint_u32(data, offset, size)
        .ok_or_else(|| malformed(rt, "Malformed varint for RLE count"))?;
    reader::validate_count("RLE", count, size - *offset, 2).map_err(|failure| failure.raise(rt))?;
    if u64::from(count) > isize::MAX as u64 - *replayed {
        return Err(rt.raise(
            Exc::OverflowError,
            "Sample count exceeds Py_ssize_t maximum",
        ));
    }
    reader.count(|stats| {
        stats.repeat_records += 1;
        stats.repeat_samples += u64::from(count);
    });
    let mut stack = [0; format::MAX_STACK_DEPTH];
    let depth = {
        let threads = reader.threads.borrow();
        let current = &threads[thread].stack;
        stack[..current.len()].copy_from_slice(current);
        current.len()
    };
    let stack = &stack[..depth];
    let mut batch: Option<Gc<list::List>> = None;
    let mut batch_status = 0;
    let mut batch_size = 0;
    for index in 0..count {
        let delta = format::varint(data, offset, size)
            .ok_or_else(|| malformed(rt, "Malformed varint in RLE sample data"))?;
        let Some(&status) = data.get(*offset) else {
            return Err(malformed(rt, "Unexpected end of sample data in RLE"));
        };
        *offset += 1;
        let timestamp = {
            let mut threads = reader.threads.borrow_mut();
            let state = &mut threads[thread];
            state.prev_timestamp = state.prev_timestamp.wrapping_add(delta);
            state.prev_timestamp
        };
        if index == 0 || status != batch_status || batch_size >= MAX_RLE_BATCH {
            if let Some(timestamps) = batch {
                let ids = (thread_id, interpreter, batch_status);
                emit(rt, replay, ids, stack, timestamps.value(rt))?;
            }
            let fresh = list::from_slice(rt, &[])?;
            batch = Gc::<list::List>::downcast(fresh);
            batch_status = status;
            batch_size = 0;
        }
        let timestamps = batch.expect("a batch is open");
        let timestamp = uint(rt, timestamp)?;
        list::append(rt, timestamps, timestamp)?;
        batch_size += 1;
    }
    if let Some(timestamps) = batch {
        let ids = (thread_id, interpreter, batch_status);
        emit(rt, replay, ids, stack, timestamps.value(rt))?;
    }
    *replayed += u64::from(count);
    reader.count(|stats| stats.total_samples += u64::from(count));
    if *replayed % PROGRESS_INTERVAL < u64::from(count) {
        report_progress(rt, replay, *replayed)?;
    }
    Ok(())
}

/// A `STACK_FULL`, `STACK_SUFFIX` or `STACK_POP_PUSH` record: one sample.
fn replay_stack(
    rt: &mut Rt,
    replay: &Replay,
    (thread, thread_id, interpreter): (usize, u64, u32),
    encoding: u8,
    offset: &mut usize,
) -> PyResult<()> {
    let reader = &*replay.reader;
    let data = reader.samples();
    let size = data.len();
    let delta = format::varint(data, offset, size)
        .ok_or_else(|| malformed(rt, "Malformed varint in sample data"))?;
    let Some(&status) = data.get(*offset) else {
        return Err(malformed(rt, "Unexpected end of sample data"));
    };
    *offset += 1;
    let mut stack = [0; format::MAX_STACK_DEPTH];
    let decoded = {
        let mut threads = reader.threads.borrow_mut();
        let state = &mut threads[thread];
        state.prev_timestamp = state.prev_timestamp.wrapping_add(delta);
        reader::decode_stack(encoding, &mut state.stack, data, offset).map(|()| {
            stack[..state.stack.len()].copy_from_slice(&state.stack);
            (state.prev_timestamp, state.stack.len())
        })
    };
    let (timestamp, depth) = decoded.map_err(|failure| failure.raise(rt))?;
    reader.count(|stats| {
        match encoding {
            format::STACK_FULL => stats.full_records += 1,
            format::STACK_SUFFIX => stats.suffix_records += 1,
            _ => stats.pop_push_records += 1,
        }
        stats.stack_reconstructions += 1;
    });
    let timestamp = uint(rt, timestamp)?;
    let timestamps = list::from_slice(rt, &[timestamp])?;
    emit(
        rt,
        replay,
        (thread_id, interpreter, status),
        &stack[..depth],
        timestamps,
    )
}

/// `emit_sample`: `collector.collect([InterpreterInfo(id, [ThreadInfo(...)])], timestamps)`.
fn emit(
    rt: &mut Rt,
    replay: &Replay,
    (thread_id, interpreter, status): (u64, u32, u8),
    stack: &[u32],
    timestamps: Value,
) -> PyResult<()> {
    let reader = &*replay.reader;
    let frames = list::from_slice(rt, &[])?;
    let frame_list = Gc::<list::List>::downcast(frames).expect("a new list");
    for &index in stack {
        let Some(frame) = reader.frames.get(index as usize).copied() else {
            return Err(rt.raise(Exc::ValueError, format!("Invalid frame index: {index}")));
        };
        if frame.filename >= reader.strings_count || frame.funcname >= reader.strings_count {
            return Err(rt.raise(Exc::ValueError, "Invalid string index in frame"));
        }
        let location = if frame.lineno == NO_LOCATION {
            Value::NONE
        } else {
            let lineno = int::from_i64(rt, i64::from(frame.lineno))?;
            let end_lineno = int::from_i64(rt, i64::from(frame.end_lineno))?;
            let column = int::from_i64(rt, i64::from(frame.column))?;
            let end_column = int::from_i64(rt, i64::from(frame.end_column))?;
            tuple::from_slice(rt, &[lineno, end_lineno, column, end_column])?
        };
        let opcode = if frame.opcode == format::OPCODE_NONE {
            Value::NONE
        } else {
            int::from_i64(rt, i64::from(frame.opcode))?
        };
        let filename = list::item_at(replay.strings, frame.filename as usize)
            .expect("the string table holds every string");
        let funcname = list::item_at(replay.strings, frame.funcname as usize)
            .expect("the string table holds every string");
        let fields = [filename, location, funcname, opcode];
        let info = super::new_struct(rt, &super::FRAME_INFO, &fields)?;
        list::append(rt, frame_list, info)?;
    }
    let thread_id = uint(rt, thread_id)?;
    let status = int::from_i64(rt, i64::from(status))?;
    let thread = super::new_struct(rt, &super::THREAD_INFO, &[thread_id, status, frames])?;
    let threads = list::from_slice(rt, &[thread])?;
    let interpreter = uint(rt, u64::from(interpreter))?;
    let info = super::new_struct(rt, &super::INTERPRETER_INFO, &[interpreter, threads])?;
    let sample = list::from_slice(rt, &[info])?;
    let name = intern::intern_static(rt, "collect")?;
    let collect = attribute::getattr(rt, replay.collector, name)?;
    call::call(rt, collect, &[sample, timestamps], Value::NONE)?;
    Ok(())
}

/// `binary_reader_get_info`.
fn get_info(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (reader, _) = open_reader(rt, this)?;
    let [major, minor, micro] = reader.python_version.map(i64::from);
    let major = int::from_i64(rt, major)?;
    let minor = int::from_i64(rt, minor)?;
    let micro = int::from_i64(rt, micro)?;
    let python = tuple::from_slice(rt, &[major, minor, micro])?;
    let table = counters(rt, &[("version", u64::from(format::VERSION))])?;
    set(rt, table, "python_version", python)?;
    for (name, value) in [
        ("start_time_us", reader.start_time_us),
        ("sample_interval_us", reader.sample_interval_us),
        ("sample_count", reader.sample_count),
        ("thread_count", u64::from(reader.thread_count)),
        ("string_count", u64::from(reader.strings_count)),
        ("frame_count", u64::from(reader.frames_count)),
    ] {
        let value = uint(rt, value)?;
        set(rt, table, name, value)?;
    }
    let compression = int::from_i64(rt, i64::from(reader.compression))?;
    set(rt, table, "compression_type", compression)?;
    let duration = reader.duration.map_or(Value::NONE, Value::from_f64);
    set(rt, table, "duration_sec", duration)?;
    let rate = reader.sample_rate.map_or(Value::NONE, Value::from_f64);
    set(rt, table, "sample_rate", rate)?;
    let present = reader.stats_present;
    let error_rate = optional_float(
        present & format::STATS_HAS_ERROR_RATE != 0,
        reader.error_rate,
    );
    set(rt, table, "error_rate", error_rate)?;
    let missed = optional_float(
        present & format::STATS_HAS_MISSED != 0,
        reader.missed_samples,
    );
    set(rt, table, "missed_samples", missed)?;
    let mode = optional_int(rt, reader.mode)?;
    set(rt, table, "mode", mode)?;
    let features = optional_int(rt, reader.capture_features)?;
    set(rt, table, "capture_features", features)?;
    Ok(table.value(rt))
}

/// `binary_reader_get_stats`.
fn reader_stats(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (reader, _) = open_reader(rt, this)?;
    let stats = reader.stats.get();
    let records =
        stats.repeat_records + stats.full_records + stats.suffix_records + stats.pop_push_records;
    let table = counters(
        rt,
        &[
            ("repeat_records", stats.repeat_records),
            ("repeat_samples", stats.repeat_samples),
            ("full_records", stats.full_records),
            ("suffix_records", stats.suffix_records),
            ("pop_push_records", stats.pop_push_records),
            ("total_records", records),
            ("total_samples", stats.total_samples),
            ("stack_reconstructions", stats.stack_reconstructions),
        ],
    )?;
    Ok(table.value(rt))
}

/// `BinaryReader.close()`.
fn reader_close(_: &mut Rt, this: Value) -> PyResult<Value> {
    let state = reader_object(&this);
    let reader = state.reader.borrow_mut().take();
    drop(reader);
    state.strings.set(Value::NONE);
    Ok(Value::NONE)
}

/// `BinaryReader.__exit__(exc_type=None, exc_val=None, exc_tb=None)`: closes the reader.
fn reader_exit(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [_, _, _] = clinic::bind(rt, &EXIT, args, names)?;
    reader_close(rt, this)?;
    Ok(Value::FALSE)
}

fn sample_count(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let count = reader_object(&this)
        .reader
        .borrow()
        .as_ref()
        .map_or(0, |reader| reader.sample_count);
    uint(rt, count)
}

fn sample_interval(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let interval = reader_object(&this)
        .reader
        .borrow()
        .as_ref()
        .map_or(0, |reader| reader.sample_interval_us);
    uint(rt, interval)
}

static READER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(reader_new)),
    MethodDef::method("__init__", NativeFn::Keywords(reader_init)).with_doc(INIT_DOC),
    MethodDef::method("replay", NativeFn::Keywords(replay)).with_doc(
        "replay($self, /, collector, progress_callback=None)\n--\n\nReplay samples through a \
         collector.\n\nArguments:\n    collector: Collector object with collect() method\n    \
         progress_callback: Optional callable(current, total)\n\nReturns:\n    Number of \
         samples replayed",
    ),
    MethodDef::method("get_info", NativeFn::NoArgs(get_info)).with_doc(
        "get_info($self, /)\n--\n\nGet metadata about the binary file.\n\nReturns:\n    Dict \
         with file metadata",
    ),
    MethodDef::method("get_stats", NativeFn::NoArgs(reader_stats)).with_doc(
        "get_stats($self, /)\n--\n\nGet reconstruction statistics from replay.\n\nReturns a \
         dict with statistics about record types decoded and\nsamples reconstructed during \
         replay.",
    ),
    MethodDef::method("close", NativeFn::NoArgs(reader_close))
        .with_doc("close($self, /)\n--\n\nClose the reader and free resources."),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter))
        .with_doc("__enter__($self, /)\n--\n\nEnter context manager."),
    MethodDef::method("__exit__", NativeFn::Keywords(reader_exit)).with_doc(
        "__exit__($self, /, exc_type=None, exc_val=None, exc_tb=None)\n--\n\nExit context \
         manager, closing the file.",
    ),
    MethodDef::getter("sample_count", sample_count).with_doc("Number of samples in file"),
    MethodDef::getter("sample_interval_us", sample_interval)
        .with_doc("Sample interval in microseconds"),
];

// ---------------------------------------------------------------------------------------
// Module
// ---------------------------------------------------------------------------------------

#[cfg_attr(
    not(all(x2_zstd, x2_dlopen_zstd)),
    expect(
        clippy::missing_const_for_fn,
        reason = "only the opened-on-first-use libzstd makes the answer run-time"
    )
)]
fn zstd_available(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::from_bool(zstd::available()))
}

static ZSTD_AVAILABLE: MethodDef = MethodDef::method(
    "zstd_available",
    NativeFn::NoArgs(zstd_available),
)
.with_doc(
    "zstd_available($module, /)\n--\n\nCheck if zstd compression is available.\n\nReturns:\n    \
     True if zstd available, False otherwise",
);

/// Adds `BinaryWriter`, `BinaryReader` and `zstd_available` to `_remote_debugging`.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (key, name, methods) in [
        (&WRITER_TYPE, "BinaryWriter", WRITER_METHODS),
        (&READER_TYPE, "BinaryReader", READER_METHODS),
    ] {
        let ty = if let Some(ty) = vm.registered_type(key) {
            ty
        } else {
            let ty = typeops::new_static_type(
                &mut vm.rt,
                &StaticTypeSpec {
                    name,
                    module: "_remote_debugging",
                    doc: None,
                    layout: native::layout(0),
                    flags: TypeFlags::NONE,
                    methods,
                },
                &[],
            )?;
            vm.register_type(key, ty);
            ty
        };
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    crate::module::native(&mut vm.rt, module, &ZSTD_AVAILABLE)?;
    Ok(())
}
