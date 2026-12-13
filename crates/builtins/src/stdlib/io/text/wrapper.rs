use core::hint::cold_path;

use super::*;
use crate::stdlib::release::NativeMutex;

mod position;

struct Text {
    buffer: Cell<Value>,
    /// CPython's cached FileIO, or the identity of an exact BufferedWriter's BytesIO.
    /// The latter is non-owning: reinitializing the writer may replace that raw object.
    raw: Cell<Value>,
    raw_is_bytes: Cell<bool>,
    encoder: Cell<Value>,
    native: Cell<codec::Native>,
    write_newline: Cell<&'static [u8]>,
    decoder: Cell<Value>,
    encoding: Cell<Value>,
    errors: Cell<Value>,
    newline: Cell<Value>,
    initialized: Cell<bool>,
    detached: Cell<bool>,
    readable: Cell<bool>,
    writable: Cell<bool>,
    seekable: Cell<bool>,
    read1: Cell<bool>,
    line_buffering: Cell<bool>,
    write_through: Cell<bool>,
    finalizing: Cell<bool>,
    standard_stream: Cell<bool>,
    telling: Cell<bool>,
    has_read: Cell<bool>,
    eof: Cell<bool>,
    /// Held for the duration of a public operation, which may release the GIL in the buffer's
    /// raw calls: a nested call from the same thread raises, another thread waits.
    lock: NativeMutex,
    chunk_size: Cell<usize>,
    bytes_per_char: Cell<f64>,
    /// The text the decoder returned for the latest chunk (a `str`, or `None` before the
    /// first), of which the first `used` code points have been consumed.
    decoded: Cell<Value>,
    used: Cell<usize>,
    pending: RefCell<Vec<u8>>,
    snapshot: RefCell<Vec<u8>>,
    snapshot_pos: Cell<i64>,
    snapshot_flags: Cell<Value>,
    snapshot_valid: Cell<bool>,
    /// Allocated as an exact `TextIOWrapper`. Its class is immutable, so `__class__`
    /// assignment can never make a subclass instance exact or an exact one a subclass.
    exact: bool,
    /// Keys version of an instance dict last seen without a `write` key (0: none).
    write_keys: Cell<u32>,
}

// SAFETY: every Python edge is traced; Rust vectors contain only code points or bytes.
// No destructor calls Python or touches another GC object.
unsafe impl native::NativeObject for Text {
    fn trace(&self, tracer: &mut gc::Tracer) {
        if !self.raw_is_bytes.get() {
            tracer.value(self.raw.get());
        }
        for value in [
            self.buffer.get(),
            self.encoder.get(),
            self.decoder.get(),
            self.encoding.get(),
            self.errors.get(),
            self.newline.get(),
            self.snapshot_flags.get(),
            self.decoded.get(),
        ] {
            tracer.value(value);
        }
    }
    fn external_bytes(&self) -> usize {
        self.pending.borrow().capacity() + self.snapshot.borrow().capacity()
    }
}

fn state(this: &Value) -> &Text {
    native::get(this).expect("TextIOWrapper payload")
}

/// Reports the owned binary layer without invoking a Python buffer property.
pub(super) fn shutdown_children(this: Value) -> Option<[Value; 2]> {
    native::get::<Text>(&this).map(|stream| [stream.buffer.get(), Value::NONE])
}

/// Prepares an ordinary text wrapper for its warning and close sequence.
pub(super) fn prepare_finalizer(this: Value) -> bool {
    let Some(stream) = native::get::<Text>(&this) else {
        return false;
    };
    if stream.standard_stream.get() {
        return false;
    }
    stream.finalizing.set(true);
    true
}

/// Marks the canonical standard-stream payload without running Python.
pub(super) fn mark_standard(this: Value) -> bool {
    let Some(stream) = native::get::<Text>(&this) else {
        return false;
    };
    stream.standard_stream.set(true);
    true
}

/// Tests whether this is a canonical standard-stream payload.
pub(super) fn is_standard(this: Value) -> bool {
    native::get::<Text>(&this).is_some_and(|stream| stream.standard_stream.get())
}

fn ready(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let stream = state(&this);
    if !stream.initialized.get() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on uninitialized object"));
    }
    if stream.detached.get() {
        return Err(rt.raise(Exc::ValueError, "underlying buffer has been detached"));
    }
    Ok(stream.buffer.get())
}

fn open(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    let stream = state(&this);
    let raw = stream.raw.get();
    // SAFETY: installed methods receive the runtime embedded in a live VmThread.
    let closed = if !raw.is_none()
        && !stream.raw_is_bytes.get()
        && unsafe { VmThread::from_rt(rt) }.is_registered_exact(this, &TEXT_IO_WRAPPER)
    {
        super::super::file::closed(rt, raw)?.as_bool()
    } else {
        let closed = super::super::buffered::stream_closed(rt, buffer)?;
        number::truthy(rt, closed)?
    };
    if closed {
        return Err(closed_error(rt));
    }
    Ok(buffer)
}

/// Cache exact FileIO for ordinary `closed` checks and exact writer/BytesIO for direct writes.
fn cached_raw(rt: &mut Rt, buffer: Value) -> PyResult<(Value, bool)> {
    // SAFETY: installed methods receive the runtime embedded in a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let writer = vm.is_registered_exact(buffer, &super::super::BUFFERED_WRITER);
    if !writer
        && !vm.is_registered_exact(buffer, &super::super::BUFFERED_READER)
        && !vm.is_registered_exact(buffer, &super::super::BUFFERED_RANDOM)
    {
        return Ok((Value::NONE, false));
    }
    let Some(raw) = optional_attr(rt, buffer, "raw")? else {
        return Ok((Value::NONE, false));
    };
    // SAFETY: as above.
    let vm = unsafe { VmThread::from_rt(rt) };
    Ok(if writer && vm.is_registered_exact(raw, &super::super::BYTES_IO) {
        (raw, true)
    } else if vm.is_registered_exact(raw, &super::super::FILE_IO) {
        (raw, false)
    } else {
        (Value::NONE, false)
    })
}

fn guarded<T>(rt: &mut Rt, this: Value, body: impl FnOnce(&mut Rt) -> PyResult<T>) -> PyResult<T> {
    let lock = &state(&this).lock;
    let _held = if let Some(guard) = lock.try_lock(rt) {
        guard
    } else {
        if lock.held_here(rt) {
            return Err(rt.raise(Exc::RuntimeError, "reentrant call inside TextIOWrapper"));
        }
        lock.lock(rt)
    };
    body(rt)
}

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("TextIOWrapper class");
    let exact = class == ty(rt, &TEXT_IO_WRAPPER);
    native::alloc(
        rt,
        class,
        Text {
            buffer: Cell::new(Value::NONE),
            raw: Cell::new(Value::NONE),
            raw_is_bytes: Cell::new(false),
            encoder: Cell::new(Value::NONE),
            native: Cell::new(codec::Native::None),
            write_newline: Cell::new(b"\n"),
            decoder: Cell::new(Value::NONE),
            encoding: Cell::new(Value::NONE),
            errors: Cell::new(Value::NONE),
            newline: Cell::new(Value::NONE),
            initialized: Cell::new(false),
            detached: Cell::new(false),
            readable: Cell::new(false),
            writable: Cell::new(false),
            seekable: Cell::new(false),
            read1: Cell::new(false),
            line_buffering: Cell::new(false),
            write_through: Cell::new(false),
            finalizing: Cell::new(false),
            standard_stream: Cell::new(false),
            telling: Cell::new(false),
            has_read: Cell::new(false),
            eof: Cell::new(false),
            lock: NativeMutex::new(),
            chunk_size: Cell::new(8192),
            bytes_per_char: Cell::new(0.0),
            decoded: Cell::new(Value::NONE),
            used: Cell::new(0),
            pending: RefCell::new(Vec::new()),
            snapshot: RefCell::new(Vec::new()),
            snapshot_pos: Cell::new(0),
            snapshot_flags: Cell::new(Value::int(0).expect("zero")),
            snapshot_valid: Cell::new(false),
            exact,
            write_keys: Cell::new(0),
        },
    )
}

fn validate_parameter(rt: &mut Rt, value: Value, parameter: &str) -> PyResult<Value> {
    let value_str = text(rt, value, parameter)?;
    if string::code_points(value_str).any(|cp| cp == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(value)
}

fn validate_newline(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_none() {
        return Ok(value);
    }
    let value_str = text(rt, value, "newline")?;
    if !matches!(value_str.to_string().as_str(), "" | "\n" | "\r" | "\r\n") {
        let value_repr = repr::repr(rt, value)?;
        let value_repr = Gc::<string::Str>::downcast(value_repr)
            .expect("repr")
            .to_string();
        return Err(rt.raise(
            Exc::ValueError,
            format!("illegal newline value: {value_repr}"),
        ));
    }
    Ok(value)
}

fn universal(this: Value) -> bool {
    let newline = state(&this).newline.get();
    newline.is_none() || Gc::<string::Str>::downcast(newline).is_some_and(|s| string::len(s) == 0)
}

fn make_decoder(rt: &mut Rt, encoding: Value, errors: Value, newline: Value) -> PyResult<Value> {
    let decoder = codec::create(rt, encoding, errors, true)?;
    let universal = newline.is_none()
        || Gc::<string::Str>::downcast(newline).is_some_and(|s| string::len(s) == 0);
    if !universal {
        return Ok(decoder);
    }
    let class = ty(rt, &INCREMENTAL_NEWLINE_DECODER).value(rt);
    call::call(
        rt,
        class,
        &[decoder, Value::from_bool(newline.is_none()), errors],
        Value::NONE,
    )
}

fn setup_codecs(
    rt: &mut Rt,
    this: Value,
    encoding: Value,
    errors: Value,
    newline: Value,
) -> PyResult<()> {
    let decoder = if state(&this).readable.get() {
        make_decoder(rt, encoding, errors, newline)?
    } else {
        Value::NONE
    };
    let encoder = if state(&this).writable.get() {
        codec::create(rt, encoding, errors, false)?
    } else {
        Value::NONE
    };
    state(&this).decoder.set(decoder);
    state(&this).encoder.set(encoder);
    state(&this).native.set(codec::native_encoding(rt, encoder));
    let replacement: &'static [u8] = match Gc::<string::Str>::downcast(newline)
        .as_ref()
        .and_then(string::narrow_units)
    {
        Some(b"\r\n") => b"\r\n",
        Some(b"\r") => b"\r",
        _ => b"\n",
    };
    state(&this).write_newline.set(replacement);
    state(&this).encoding.set(encoding);
    state(&this).errors.set(errors);
    state(&this).newline.set(newline);
    barrier(rt, this);
    if !encoder.is_none() && state(&this).seekable.get() {
        let buffer = state(&this).buffer.get();
        let position = call_method(rt, buffer, "tell", &[])?;
        if int::to_i64(position) != Some(0) {
            call_method(rt, encoder, "setstate", &[Value::int(0).expect("zero")])?;
        }
    }
    Ok(())
}

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [
        buffer,
        encoding,
        errors,
        newline,
        line_buffering,
        write_through,
    ] = bind(
        rt,
        "TextIOWrapper",
        args,
        names,
        [
            "buffer",
            "encoding",
            "errors",
            "newline",
            "line_buffering",
            "write_through",
        ],
        1,
        6,
    )?;
    let encoding = if encoding.is_missing() || encoding.is_none() {
        // SAFETY: native I/O functions run on the runtime embedded in a `VmThread`.
        if vm::program::flags(unsafe { VmThread::from_rt(rt) }).utf8_mode {
            intern::intern_static(rt, "utf-8")?
        } else {
            crate::stdlib::locale::locale_encoding(rt)?
        }
    } else {
        let value = validate_parameter(rt, encoding, "encoding")?;
        if Gc::<string::Str>::downcast(value)
            .expect("encoding")
            .to_string()
            == "locale"
        {
            crate::stdlib::locale::locale_encoding(rt)?
        } else {
            value
        }
    };
    let errors = if errors.is_missing() || errors.is_none() {
        string::from_str(rt, "strict")?
    } else {
        validate_parameter(rt, errors, "errors")?
    };
    let newline = validate_newline(rt, default(newline, Value::NONE))?;
    let line_buffering = number::truthy(rt, default(line_buffering, Value::FALSE))?;
    let write_through = number::truthy(rt, default(write_through, Value::FALSE))?;
    let value = call_method(rt, buffer, "readable", &[])?;
    let readable = number::truthy(rt, value)?;
    let value = call_method(rt, buffer, "writable", &[])?;
    let writable = number::truthy(rt, value)?;
    let value = call_method(rt, buffer, "seekable", &[])?;
    let seekable = number::truthy(rt, value)?;
    let read1 = optional_attr(rt, buffer, "read1")?.is_some();
    let (raw, raw_is_bytes) = cached_raw(rt, buffer)?;
    state(&this).buffer.set(buffer);
    state(&this).raw.set(raw);
    state(&this).raw_is_bytes.set(raw_is_bytes);
    state(&this).readable.set(readable);
    state(&this).writable.set(writable);
    state(&this).seekable.set(seekable);
    state(&this).read1.set(read1);
    state(&this).line_buffering.set(line_buffering);
    state(&this).write_through.set(write_through);
    state(&this).telling.set(seekable);
    state(&this).detached.set(false);
    state(&this).initialized.set(false);
    barrier(rt, this);
    setup_codecs(rt, this, encoding, errors, newline)?;
    clear_read(this);
    state(&this).has_read.set(false);
    state(&this).pending.borrow_mut().clear();
    state(&this).initialized.set(true);
    // A wrapper `close` withdrew from finalization is open again, and so are the streams
    // over it that withdrew while it was closed.
    let reopened = super::super::marked_closed(rt, this);
    super::super::mark_open(rt, this);
    if reopened {
        if rt.type_of(this).has_flags(TypeFlags::HAS_FINALIZER) {
            rt.register_finalizer(this);
        }
        super::super::reregister_streams_over(rt, this);
    }
    Ok(Value::NONE)
}

fn clear_read(this: Value) {
    let stream = state(&this);
    stream.decoded.set(Value::NONE);
    stream.used.set(0);
    stream.snapshot.borrow_mut().clear();
    stream.snapshot_valid.set(false);
    stream.eof.set(false);
    stream.has_read.set(false);
    stream.bytes_per_char.set(0.0);
}

/// The text the decoder returned for the latest chunk, if any.
fn decoded(this: Value) -> Option<Gc<string::Str>> {
    Gc::<string::Str>::downcast(state(&this).decoded.get())
}

/// Code points in the latest decoded chunk.
fn decoded_len(this: Value) -> usize {
    decoded(this).map_or(0, string::len)
}

/// Text gathered by `read` and `readline`: up to two pieces as a string (a result within one
/// chunk is a single substring, one that crosses a chunk boundary one concatenation), later
/// pieces as code points, so a result spanning many chunks still costs one copy of each.
enum Gathered {
    Empty,
    One(Value),
    Two(Value),
    Many(Vec<u32>),
}

impl Gathered {
    /// Appends code points `start..end` of `text`.
    fn push(
        &mut self,
        rt: &mut Rt,
        text: Gc<string::Str>,
        start: usize,
        end: usize,
    ) -> PyResult<()> {
        if start == end {
            return Ok(());
        }
        match self {
            Self::Empty => *self = Self::One(string::substring(rt, text, start, end)?),
            Self::One(first) => {
                let first = Gc::<string::Str>::downcast(*first).expect("gathered text");
                let piece = string::substring(rt, text, start, end)?;
                let piece = Gc::<string::Str>::downcast(piece).expect("substring");
                *self = Self::Two(string::concat(rt, first, piece)?);
            }
            Self::Two(first) => {
                let first = Gc::<string::Str>::downcast(*first).expect("gathered text");
                let mut points = Vec::with_capacity(string::len(first) + end - start);
                push_range(&mut points, first, 0, string::len(first));
                push_range(&mut points, text, start, end);
                *self = Self::Many(points);
            }
            Self::Many(points) => push_range(points, text, start, end),
        }
        Ok(())
    }

    fn finish(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::Empty => Ok(rt.shared().consts.empty_str),
            Self::One(text) | Self::Two(text) => Ok(text),
            Self::Many(points) => string::from_code_points(rt, &points),
        }
    }
}

/// Appends code points `start..end` of `text` to `points`.
fn push_range(points: &mut Vec<u32>, text: Gc<string::Str>, start: usize, end: usize) {
    match string::narrow_units(&text) {
        Some(units) => points.extend(units[start..end].iter().map(|&unit| u32::from(unit))),
        None => points.extend((start..end).map(|index| string::code_point_at(text, index))),
    }
}

const ONES: u64 = 0x0101_0101_0101_0101;

/// The high bit of every zero byte of `word` set, and possibly of bytes above the first
/// one (a borrow): the lowest set bit marks the first zero byte exactly.
const fn zero_bytes(word: u64) -> u64 {
    word.wrapping_sub(ONES) & !word & 0x8080_8080_8080_8080
}

/// Offset of the first byte of `units` that `matches`, where `hits` marks the matching bytes
/// of a little-endian word as [`zero_bytes`] does: sixteen bytes per step, then one word,
/// then bytes.
#[inline(always)]
fn find_by_word(
    units: &[u8],
    hits: impl Fn(u64) -> u64,
    matches: impl Fn(u8) -> bool,
) -> Option<usize> {
    let first = |word: u64| (word.trailing_zeros() / 8) as usize;
    let (words, _) = units.as_chunks::<8>();
    let (pairs, single) = words.as_chunks::<2>();
    for (index, [low, high]) in pairs.iter().enumerate() {
        let (low, high) = (
            hits(u64::from_le_bytes(*low)),
            hits(u64::from_le_bytes(*high)),
        );
        if low | high != 0 {
            let offset = if low != 0 {
                first(low)
            } else {
                8 + first(high)
            };
            return Some(index * 16 + offset);
        }
    }
    let mut skipped = pairs.len() * 16;
    if let [word] = single {
        let word = hits(u64::from_le_bytes(*word));
        if word != 0 {
            return Some(skipped + first(word));
        }
        skipped += 8;
    }
    units[skipped..]
        .iter()
        .position(|&unit| matches(unit))
        .map(|offset| skipped + offset)
}

/// Offset of the first byte of `units` equal to `target`.
pub(in crate::stdlib::io) fn find_unit(units: &[u8], target: u8) -> Option<usize> {
    let spread = ONES * u64::from(target);
    find_by_word(
        units,
        |word| zero_bytes(word ^ spread),
        |unit| unit == target,
    )
}

/// Offset of the first byte of `units` equal to `a` or `b`.
pub(in crate::stdlib::io) fn find_either_unit(units: &[u8], a: u8, b: u8) -> Option<usize> {
    if a == b {
        return find_unit(units, a);
    }
    let (spread_a, spread_b) = (ONES * u64::from(a), ONES * u64::from(b));
    find_by_word(
        units,
        |word| zero_bytes(word ^ spread_a) | zero_bytes(word ^ spread_b),
        |unit| unit == a || unit == b,
    )
}

/// Offset from `start` of the first code point in `start..end` of `text` equal to `a` or `b`.
fn find_either(text: Gc<string::Str>, start: usize, end: usize, a: u32, b: u32) -> Option<usize> {
    match string::narrow_units(&text) {
        // A target above U+00FF never occurs in Latin-1 units: search for the other alone.
        Some(units) => match (u8::try_from(a).ok(), u8::try_from(b).ok()) {
            (Some(a), Some(b)) => find_either_unit(&units[start..end], a, b),
            (Some(only), None) | (None, Some(only)) => find_unit(&units[start..end], only),
            (None, None) => None,
        },
        None => (start..end).position(|index| {
            let cp = string::code_point_at(text, index);
            cp == a || cp == b
        }),
    }
}

/// Offset from `start` of the first complete `newline` (`"\n"`, `"\r"` or `"\r\n"`) in
/// `start..end` of `text`.
fn find_newline(text: Gc<string::Str>, start: usize, end: usize, newline: &[u32]) -> Option<usize> {
    let (&first, rest) = newline.split_first()?;
    let mut from = start;
    while let Some(at) = find_either(text, from, end, first, first) {
        let index = from + at;
        if rest.iter().enumerate().all(|(offset, &cp)| {
            index + 1 + offset < end && string::code_point_at(text, index + 1 + offset) == cp
        }) {
            return Some(index - start);
        }
        from = index + 1;
    }
    None
}

fn decoder_state(rt: &mut Rt, decoder: Value) -> PyResult<(Vec<u8>, Value)> {
    let result = call_method(rt, decoder, "getstate", &[])?;
    let (buffer, flags) = tuple_state(rt, result)?;
    let data = buffer::to_vec(rt, buffer)?;
    if !rt.has_type_flags(flags, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "illegal decoder state"));
    }
    Ok((data, flags))
}

fn set_decoder_state(rt: &mut Rt, decoder: Value, flags: Value) -> PyResult<()> {
    let value = tuple::from_slice(rt, &[rt.shared().consts.empty_bytes, flags])?;
    call_method(rt, decoder, "setstate", &[value])?;
    Ok(())
}

fn read_chunk(rt: &mut Rt, this: Value, size_hint: usize) -> PyResult<bool> {
    let buffer = state(&this).buffer.get();
    let decoder = state(&this).decoder.get();
    let snapshot = state(&this).telling.get();
    let (mut input, flags) = if snapshot {
        decoder_state(rt, decoder)?
    } else {
        (Vec::new(), Value::int(0).expect("zero"))
    };
    let estimate = (state(&this).bytes_per_char.get().max(1.0) * size_hint as f64) as usize;
    let amount = int::from_i128(rt, state(&this).chunk_size.get().max(estimate) as i128)?;
    let method = if state(&this).read1.get() {
        "read1"
    } else {
        "read"
    };
    let result = call_method(rt, buffer, method, &[amount])?;
    if result.is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "underlying {method}() should have returned a bytes-like object, not 'NoneType'"
            ),
        ));
    }
    // A native bytes-like chunk is copied only for the position snapshot.
    let native_len = bytes::len(result).filter(|_| !snapshot);
    let data = match native_len.map_or_else(|| buffer::to_vec(rt, result), |_| Ok(Vec::new())) {
        Ok(data) => data,
        Err(_) if rt.catch(Exc::TypeError) => {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "underlying {method}() should have returned a bytes-like object, not '{}'",
                    rt.type_name(result)
                ),
            ));
        }
        Err(error) => return Err(error),
    };
    let data_len = native_len.unwrap_or(data.len());
    let eof = data_len == 0;
    let result = call_method(rt, decoder, "decode", &[result, Value::from_bool(eof)])?;
    let Some(result) = Gc::<string::Str>::downcast(result) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "decoder should return a string result, not '{}'",
                rt.type_name(result)
            ),
        ));
    };
    state(&this).decoded.set(result.value(rt));
    barrier(rt, this);
    state(&this).used.set(0);
    let length = string::len(result);
    state(&this).bytes_per_char.set(if length == 0 {
        0.0
    } else {
        data_len as f64 / length as f64
    });
    state(&this).eof.set(eof && length == 0);
    state(&this).has_read.set(true);
    if snapshot {
        input.extend_from_slice(&data);
        *state(&this).snapshot.borrow_mut() = input;
        state(&this).snapshot_flags.set(flags);
        state(&this).snapshot_valid.set(true);
        barrier(rt, this);
    }
    super::super::sync_payload::<Text>(rt, this)?;
    Ok(!eof || length != 0)
}

fn flush_pending(rt: &mut Rt, this: Value) -> PyResult<()> {
    let stream = state(&this);
    if stream.pending.borrow().is_empty() {
        return Ok(());
    }
    let buffer = stream.buffer.get();
    let length = stream.pending.borrow().len();
    if let Some(writer) = native_flush(rt, stream, &buffer, length) {
        return flush_native(rt, this, stream, writer);
    }
    let data = core::mem::take(&mut *stream.pending.borrow_mut());
    if let Some(result) = super::super::file::exact_raw_write(rt, buffer, &data) {
        recycle_pending(rt, this, stream, data)?;
        return result;
    }
    let value = bytes::from_bytes(rt, &data);
    recycle_pending(rt, this, stream, data)?;
    call_method(rt, stream.buffer.get(), "write", &[value?])?;
    Ok(())
}

/// A flush of the pending bytes that runs no Python: into an exact `BufferedWriter` over an
/// exact `BytesIO` (which may write through), or into the window of one over an exact
/// `FileIO` when they fit it (no raw write).
enum NativeFlush<'a> {
    Bytes(super::super::buffered::PlainWrite<'a>),
    Window(super::super::buffered::WindowWrite<'a>),
}

/// The [`NativeFlush`] of `length` pending bytes into `writer` (the stream's buffer), if any.
fn native_flush<'a>(
    rt: &Rt,
    stream: &Text,
    writer: &'a Value,
    length: usize,
) -> Option<NativeFlush<'a>> {
    let raw = stream.raw.get();
    if stream.raw_is_bytes.get() {
        super::super::buffered::plain_write(rt, writer, raw).map(NativeFlush::Bytes)
    } else if raw.is_none() {
        None
    } else {
        super::super::buffered::window_write(rt, writer, raw, length).map(NativeFlush::Window)
    }
}

fn flush_native(
    rt: &mut Rt,
    this: Value,
    stream: &Text,
    writer: NativeFlush<'_>,
) -> PyResult<()> {
    let data = core::mem::take(&mut *stream.pending.borrow_mut());
    let result = match writer {
        NativeFlush::Bytes(writer) => writer.write(rt, &data),
        NativeFlush::Window(writer) => {
            writer.write(&data);
            Ok(())
        }
    };
    recycle_pending(rt, this, stream, data)?;
    result
}

fn recycle_pending(rt: &mut Rt, this: Value, stream: &Text, mut data: Vec<u8>) -> PyResult<()> {
    // Keep ordinary chunk storage across flushes, but release oversized single writes.
    if data.capacity() <= stream.chunk_size.get().saturating_mul(2)
        && stream.pending.borrow().capacity() == 0
    {
        data.clear();
        *stream.pending.borrow_mut() = data;
    } else {
        drop(data);
    }
    super::super::sync_payload::<Text>(rt, this)
}

fn check_readable(rt: &mut Rt, this: Value) -> PyResult<()> {
    open(rt, this)?;
    let stream = state(&this);
    if !stream.readable.get() {
        return Err(unsupported(rt, "not readable"));
    }
    if stream.pending.borrow().is_empty() {
        return Ok(());
    }
    flush_pending(rt, this)
}

fn read_impl(rt: &mut Rt, this: Value, limit: isize) -> PyResult<Value> {
    check_readable(rt, this)?;
    state(&this).eof.set(false);
    if limit == 0 {
        return Ok(rt.shared().consts.empty_str);
    }
    if limit < 0 {
        let used = state(&this).used.get();
        let rest = match decoded(this) {
            Some(text) => string::substring(rt, text, used, string::len(text))?,
            None => rt.shared().consts.empty_str,
        };
        let buffer = state(&this).buffer.get();
        let decoder = state(&this).decoder.get();
        let data = call_method(rt, buffer, "read", &[])?;
        if data.is_none() {
            return Err(rt.raise(Exc::BlockingIOError, "Read returned None."));
        }
        let data = call_method(rt, decoder, "decode", &[data, Value::TRUE])?;
        let Some(data) = Gc::<string::Str>::downcast(data) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "decoder should return a string result, not '{}'",
                    rt.type_name(data)
                ),
            ));
        };
        if state(&this).snapshot_valid.get() {
            clear_read(this);
        } else {
            state(&this).used.set(decoded_len(this));
        }
        let rest = Gc::<string::Str>::downcast(rest).expect("decoded text");
        return string::concat(rt, rest, data);
    }
    let limit = limit as usize;
    let mut output = Gathered::Empty;
    let mut gathered = 0;
    while gathered < limit {
        let used = state(&this).used.get();
        if let Some(text) = decoded(this) {
            let take = (string::len(text) - used).min(limit - gathered);
            output.push(rt, text, used, used + take)?;
            gathered += take;
            state(&this).used.set(used + take);
        }
        if gathered == limit || state(&this).eof.get() {
            break;
        }
        if !read_chunk(rt, this, limit - gathered)? {
            break;
        }
    }
    output.finish(rt)
}

fn read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    super::super::validate_payload::<Text>(rt, this)?;
    let limit = size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    guarded(rt, this, |rt| read_impl(rt, this, limit))
}

/// The end (exclusive) of the line starting at `used` in the width-1 decoded `units` when
/// it ends inside them, for line ending `newline`: `None` for `"\n"` and a translating
/// decoder, which leaves no CR, `Some([])` for universal newlines, else the fixed newline.
/// `None` also when the line may continue in the next chunk (a final CR in universal mode)
/// and for `"\r\n"`, which the general loop handles.
fn line_end(units: &[u8], used: usize, newline: Option<&[u8]>) -> Option<usize> {
    let rest = &units[used..];
    let length = match newline {
        None | Some(b"\n") => find_unit(rest, b'\n')? + 1,
        Some(b"\r") => find_unit(rest, b'\r')? + 1,
        Some([]) => {
            let at = find_either_unit(rest, b'\n', b'\r')?;
            match rest.get(at + 1) {
                _ if rest[at] == b'\n' => at + 1,
                Some(b'\n') => at + 2,
                Some(_) => at + 1,
                None => return None,
            }
        }
        Some(_) => return None,
    };
    Some(used + length)
}

/// The next line when it ends inside the current width-1 decoded chunk: one search and
/// one substring, without the general loop's per-piece bookkeeping.
fn line_in_chunk(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let stream = state(&this);
    let Some(text) = decoded(this) else {
        return Ok(None);
    };
    let Some(units) = string::narrow_units(&text) else {
        return Ok(None);
    };
    let newline = Gc::<string::Str>::downcast(stream.newline.get());
    let used = stream.used.get();
    let Some(end) = line_end(units, used, newline.as_ref().and_then(string::narrow_units)) else {
        return Ok(None);
    };
    let line = string::substring(rt, text, used, end)?;
    stream.used.set(end);
    Ok(Some(line))
}

fn readline_impl(rt: &mut Rt, this: Value, limit: isize) -> PyResult<Value> {
    check_readable(rt, this)?;
    state(&this).eof.set(false);
    if limit < 0
        && let Some(line) = line_in_chunk(rt, this)?
    {
        return Ok(line);
    }
    let newline = state(&this).newline.get();
    let universal = universal(this);
    // A fixed newline is "\n", "\r" or "\r\n" (validated by the constructor).
    let newline: &[u32] = match Gc::<string::Str>::downcast(newline)
        .as_ref()
        .and_then(string::narrow_units)
    {
        Some(b"\r\n") => &[13, 10],
        Some(b"\r") => &[13],
        _ => &[10],
    };
    let mut output = Gathered::Empty;
    let mut gathered = 0;
    let mut last = None;
    if limit == 0 && state(&this).used.get() == decoded_len(this) {
        read_chunk(rt, this, 0)?;
    }
    while limit < 0 || gathered < limit as usize {
        let used = state(&this).used.get();
        let Some(text) = decoded(this).filter(|&text| used < string::len(text)) else {
            if state(&this).eof.get() || !read_chunk(rt, this, 0)? {
                break;
            }
            continue;
        };
        let length = string::len(text);
        let remaining = if limit < 0 {
            length - used
        } else {
            (limit as usize - gathered).min(length - used)
        };
        let end = used + remaining;
        let first = string::code_point_at(text, used);
        if universal && last == Some(13) {
            if first == 10 {
                output.push(rt, text, used, used + 1)?;
                state(&this).used.set(used + 1);
            }
            break;
        }
        if !universal && newline == [13, 10] && last == Some(13) && first == 10 {
            output.push(rt, text, used, used + 1)?;
            state(&this).used.set(used + 1);
            break;
        }
        let (take, done) = if universal {
            match find_either(text, used, end, 10, 13) {
                Some(at) if string::code_point_at(text, used + at) == 13 => {
                    if used + at + 1 < end && string::code_point_at(text, used + at + 1) == 10 {
                        (at + 2, true)
                    } else {
                        // A CR at the end of a decoded chunk may be followed by LF in
                        // the next chunk; defer the decision until that chunk is read.
                        let pending_cr = used + at + 1 == length && !state(&this).eof.get();
                        (at + 1, !pending_cr)
                    }
                }
                Some(at) => (at + 1, true),
                None => (remaining, false),
            }
        } else if let Some(at) = find_newline(text, used, end, newline) {
            (at + newline.len(), true)
        } else {
            (remaining, false)
        };
        output.push(rt, text, used, used + take)?;
        gathered += take;
        last = Some(string::code_point_at(text, used + take - 1));
        state(&this).used.set(used + take);
        if done {
            break;
        }
    }
    output.finish(rt)
}

fn readline(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    super::super::validate_payload::<Text>(rt, this)?;
    let limit = size(rt, args.first().copied().unwrap_or(Value::MISSING))?;
    guarded(rt, this, |rt| readline_impl(rt, this, limit))
}

fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::super::validate_payload::<Text>(rt, this)?;
    state(&this).telling.set(false);
    // SAFETY: installed methods receive the runtime embedded in a live VmThread.
    let exact = unsafe { VmThread::from_rt(rt) }.is_registered_exact(this, &TEXT_IO_WRAPPER);
    let result = if exact {
        guarded(rt, this, |rt| readline_impl(rt, this, -1))?
    } else {
        call_method(rt, this, "readline", &[])?
    };
    let Some(line) = Gc::<string::Str>::downcast(result) else {
        return Err(rt.raise(
            Exc::OSError,
            format!(
                "readline() should have returned a str object, not '{}'",
                rt.type_name(result)
            ),
        ));
    };
    if string::len(line) == 0 {
        state(&this).telling.set(state(&this).seekable.get());
        state(&this).snapshot_valid.set(false);
        return Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty));
    }
    Ok(result)
}

/// Appends code units that are their own encoding (ASCII text, or Latin-1 text to a Latin-1
/// stream), translating `"\n"` to `newline`.
#[expect(
    clippy::naive_bytecount,
    reason = "no `bytecount` dependency; the iterator count vectorises"
)]
fn append_units(rt: &mut Rt, stream: &Text, bytes: &[u8], newline: &[u8]) -> PyResult<()> {
    let extra = if newline.len() == 2 {
        bytes.iter().filter(|&&b| b == b'\n').count()
    } else {
        0
    };
    let mut pending = stream.pending.borrow_mut();
    if pending.try_reserve(bytes.len() + extra).is_err() {
        drop(pending);
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    }
    if matches!(newline, [b'\n']) {
        pending.extend_from_slice(bytes);
    } else {
        let mut rest = bytes;
        while let Some(at) = find_unit(rest, b'\n') {
            pending.extend_from_slice(&rest[..at]);
            pending.extend_from_slice(newline);
            rest = &rest[at + 1..];
        }
        pending.extend_from_slice(rest);
    }
    Ok(())
}

/// Appends the encoding of `input` for the wrapper's inline encoding, `false` (nothing
/// appended) when the encoder must see it: no inline encoding, text outside Latin-1 or
/// ASCII for those, or a surrogate for UTF-8, so the configured error handler sees the
/// full translated input.
fn append_native(
    rt: &mut Rt,
    stream: &Text,
    input: Gc<string::Str>,
    newline: &[u8],
) -> PyResult<bool> {
    let units = string::narrow_units(&input);
    match (stream.native.get(), units) {
        (codec::Native::None, _) => Ok(false),
        (native, Some(units)) if native == codec::Native::Latin1 || string::is_ascii(input) => {
            append_units(rt, stream, units, newline)?;
            Ok(true)
        }
        (codec::Native::Utf8, _) => append_utf8(rt, stream, input, newline),
        (codec::Native::Latin1 | codec::Native::Ascii, _) => Ok(false),
    }
}

/// Appends the UTF-8 encoding of non-ASCII `input`; `false` for a surrogate.
fn append_utf8(
    rt: &mut Rt,
    stream: &Text,
    input: Gc<string::Str>,
    newline: &[u8],
) -> PyResult<bool> {
    let memory_error = |rt: &mut Rt| rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
    if matches!(newline, [b'\n']) {
        let mut pending = stream.pending.borrow_mut();
        return match string::utf8_into(input, &mut pending) {
            Some(Ok(())) => Ok(true),
            Some(Err(_)) => {
                drop(pending);
                Err(memory_error(rt))
            }
            None => Ok(false),
        };
    }
    let mut length = 0usize;
    for cp in string::code_points(input) {
        let Some(ch) = char::from_u32(cp) else {
            return Ok(false);
        };
        length = length
            .checked_add(if ch == '\n' {
                newline.len()
            } else {
                ch.len_utf8()
            })
            .ok_or_else(|| memory_error(rt))?;
    }
    let mut pending = stream.pending.borrow_mut();
    if pending.try_reserve(length).is_err() {
        drop(pending);
        return Err(memory_error(rt));
    }
    for cp in string::code_points(input) {
        let ch = char::from_u32(cp).expect("validated Unicode scalar");
        if ch == '\n' {
            pending.extend_from_slice(newline);
        } else {
            pending.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    Ok(true)
}

/// Direct dispatch for print. Exact native wrappers have an immutable class
/// and no inline attributes: a shadowing write requires an instance dictionary.
pub fn exact_write(rt: &mut Rt, this: Value, input: Value) -> Option<PyResult<Value>> {
    if !exact_sink(rt, this) {
        return None;
    }
    let args = [this, input];
    let mut roots = abi::RootRange::new(args.as_ptr(), args.len());
    // SAFETY: the receiver and potentially freshly converted str stay rooted
    // across closed/encoder/buffer callbacks, as for an ordinary method call.
    unsafe { rt.thread_mut().link_roots(&raw mut roots) };
    let result = write(rt, this, input);
    // SAFETY: args and roots stayed at fixed addresses throughout write.
    unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
    Some(result)
}

/// Writes the UTF-8 `data` straight to the descriptor under `this` (`vm::program::STDIO_WRITE`,
/// for JavaScript's console and `process.stdout`/`process.stderr`), after whatever its text
/// and buffer layers hold, when `this` is an exact UTF-8 `TextIOWrapper` that translates no
/// newlines over an exact `BufferedWriter` over an exact `FileIO`, or over the `FileIO`
/// itself (how `sys.stdout` and `sys.stderr` start, buffered or not). One `write(2)` unless
/// the descriptor takes part of it; a non-blocking descriptor that is full is waited on, so
/// everything is written when this returns, as Node writes to files, terminals and pipes.
/// `None` declines any other stream.
#[cfg(unix)]
pub fn write_direct(rt: &mut Rt, this: Value, data: &[u8]) -> Option<PyResult<()>> {
    let stream = native::get::<Text>(&this)?;
    if !stream.exact
        || !stream.initialized.get()
        || stream.detached.get()
        || !stream.writable.get()
        || stream.write_newline.get() != b"\n"
        || !stream.decoder.get().is_none()
        || !stream.lock.is_free()
        || !is_utf8(stream.encoding.get())
        || write_shadowed(rt, this, stream)
    {
        return None;
    }
    // Unbuffered streams (`-u`, `PYTHONUNBUFFERED`) wrap the `FileIO` itself.
    let buffer = stream.buffer.get();
    let (raw, idle) = super::super::buffered::direct_raw(rt, buffer).unwrap_or((buffer, true));
    let descriptor = super::super::file::direct_descriptor(rt, raw)?;
    if !idle || !stream.pending.borrow().is_empty() {
        let flushed = abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, this);
            flush(rt, roots[0])
        });
        if let Err(error) = flushed {
            return Some(Err(error));
        }
    }
    Some(write_all(rt, descriptor, data))
}

/// Whether `encoding` names UTF-8 (`utf-8`, `UTF8`, `utf_8`): the bytes a direct write
/// sends are what the stream's encoder would make, whichever encoder object it holds.
#[cfg(unix)]
fn is_utf8(encoding: Value) -> bool {
    Gc::<string::Str>::exact(encoding).is_some_and(|name| {
        string::narrow_units(&name).is_some_and(|name| {
            name.iter()
                .filter(|&&byte| byte != b'-' && byte != b'_')
                .map(u8::to_ascii_lowercase)
                .eq(b"utf8".iter().copied())
        })
    })
}

/// `write(2)` until all of `data` is written, waiting while a non-blocking `descriptor` is full.
#[cfg(unix)]
fn write_all(rt: &mut Rt, descriptor: i32, mut data: &[u8]) -> PyResult<()> {
    use crate::stdlib::{posix::fd, release};
    while !data.is_empty() {
        match fd::write(rt, descriptor, data)? {
            Ok(written) => data = &data[written..],
            Err(errno) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => {
                let waited = release::syscall(rt, || {
                    let mut ready = libc::pollfd { fd: descriptor, events: libc::POLLOUT, revents: 0 };
                    // SAFETY: one live pollfd, no timeout.
                    release::check_size(unsafe { libc::poll(&raw mut ready, 1, -1) } as isize)
                })?;
                if let Err(errno) = waited {
                    return Err(fd::raise_errno(rt, errno, Value::NONE));
                }
            }
            Err(errno) => return Err(fd::raise_errno(rt, errno, Value::NONE)),
        }
    }
    Ok(())
}

fn exact_sink(rt: &mut Rt, this: Value) -> bool {
    native::get::<Text>(&this)
        .is_some_and(|stream| stream.exact && !write_shadowed(rt, this, stream))
}

/// The trailing field of an exact wrapper's instance dict.
const DICT_FIELD: u32 = super::super::layout().dict_field as u32;

/// Whether an instance attribute named `write` shadows the method of an exact wrapper.
/// `sys.stdout` and every text file from `open()` carry `mode` in their dict: one seen
/// without `write` is remembered by its keys version.
fn write_shadowed(rt: &mut Rt, this: Value, stream: &Text) -> bool {
    let Some(dict) =
        Gc::<objects::dict::Dict>::downcast(objects::instance::field(rt, this, DICT_FIELD))
    else {
        return false;
    };
    let seen = stream.write_keys.get();
    if seen != 0 && dict.keys_version.get() == seen {
        return false;
    }
    let Some(key) = Gc::<string::Str>::exact(rt.shared().consts.write_name) else {
        cold_path();
        return true;
    };
    if objects::dict::get_str(dict, key).is_some() {
        return true;
    }
    stream.write_keys.set(objects::dict::keys_version(rt, dict));
    false
}

/// Whether ASCII writes encode natively (the same bytes in every native codec), with `\n`
/// written as is and no decoder to reset.
fn ascii_ready(stream: &Text) -> bool {
    stream.initialized.get()
        && !stream.detached.get()
        && stream.writable.get()
        && stream.native.get() != codec::Native::None
        && stream.write_newline.get() == b"\n"
        && stream.decoder.get().is_none()
}

/// Whether two ASCII writes take the native text path without translating, running a codec
/// or flushing per write.
fn pair_ready(stream: &Text) -> bool {
    stream.lock.is_free()
        && ascii_ready(stream)
        && !stream.line_buffering.get()
        && !stream.write_through.get()
}

/// The text layer of `this` when two ASCII writes may take the native path ([`pair_ready`])
/// of an exact sink ([`exact_sink`]).
#[inline]
fn pair_sink<'a>(rt: &mut Rt, this: &'a Value) -> Option<&'a Text> {
    let stream = native::get::<Text>(this)?;
    (stream.exact && pair_ready(stream) && !write_shadowed(rt, *this, stream)).then_some(stream)
}

fn pair_closed(rt: &mut Rt, stream: &Text) -> Option<PyResult<bool>> {
    super::super::buffered::plain_writer_closed(rt, stream.buffer.get(), stream.raw.get())
}

/// Whether [`exact_write_pair`] would append `text` and `end` to `this` now (its tests,
/// with nothing written and no lock taken; a closed buffer declines).
pub fn exact_pair_fits(
    rt: &mut Rt,
    this: Value,
    text: Gc<string::Str>,
    end: Gc<string::Str>,
) -> bool {
    if !string::is_ascii(text) || !string::is_ascii(end) {
        return false;
    }
    let Some(stream) = pair_sink(rt, &this) else {
        return false;
    };
    if !matches!(pair_closed(rt, stream), Some(Ok(false))) {
        return false;
    }
    let growth = string::len(text).saturating_add(string::len(end));
    let chunk = stream.chunk_size.get();
    let len = stream.pending.borrow().len();
    let flushed = flushed_len(len, growth, string::len(end), chunk);
    len.saturating_add(growth) < chunk
        || (string::len(end) < chunk
            && native_flush(rt, stream, &stream.buffer.get(), flushed).is_some())
}

/// How many pending bytes a pair write of `growth` bytes (the last `end_len` of them its
/// end) onto `len` pending bytes flushes once they reach `chunk`: the first write's bytes
/// alone when they reach it by themselves (the end then waits in the emptied text layer),
/// otherwise both.
fn flushed_len(len: usize, growth: usize, end_len: usize, chunk: usize) -> usize {
    let first = len.saturating_add(growth - end_len);
    if first >= chunk {
        first
    } else {
        len.saturating_add(growth)
    }
}

/// Writes two ASCII strings to a native buffered sink (UTF-8, Latin-1 or ASCII: the same
/// bytes) without a callback: `print(text)`'s lean path, ahead of [`exact_write_print`].
/// Declines before appending if a required flush could run Python.
pub fn exact_write_pair(
    rt: &mut Rt,
    this: Value,
    text: Gc<string::Str>,
    end: Gc<string::Str>,
) -> Option<PyResult<Value>> {
    if !string::is_ascii(text) || !string::is_ascii(end) {
        return None;
    }
    let stream = pair_sink(rt, &this)?;
    let (text, end) = (string::narrow_units(&text)?, string::narrow_units(&end)?);
    write_ascii_pair(rt, this, stream, text.len(), end, |out| {
        // SAFETY: write_ascii_pair provides text.len() independent writable bytes.
        unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), out, text.len()) };
    })
}

/// Whether [`exact_write_print`] (without `may_flush`) would append `pieces` to `this` now:
/// its tests, with nothing written and no lock taken; a closed buffer declines.
pub(crate) fn exact_print_fits(
    rt: &mut Rt,
    this: Value,
    pieces: &crate::io::PrintPieces<'_>,
) -> bool {
    let Some(stream) = pair_sink(rt, &this) else {
        return false;
    };
    matches!(pair_closed(rt, stream), Some(Ok(false)))
        && stream
            .pending
            .borrow()
            .len()
            .checked_add(pieces.bound())
            .is_some_and(|full| full < stream.chunk_size.get())
}

/// Writes the pieces of one `print` call to an exact, unshadowed wrapper with a native
/// ASCII encoding, as their separate `write` calls would: appended to the pending bytes when
/// they stay below the flush threshold. With `may_flush`, a write-through or line-buffered
/// wrapper takes them too and flushes once, so one `print` reaches the binary layer in one
/// write. `None`, with nothing written, for every other sink and state.
pub(crate) fn exact_write_print(
    rt: &mut Rt,
    this: Value,
    pieces: &crate::io::PrintPieces<'_>,
    may_flush: bool,
) -> Option<PyResult<Value>> {
    let stream = native::get::<Text>(&this)?;
    if !stream.exact || !ascii_ready(stream) {
        return None;
    }
    let flushes = stream.line_buffering.get() || stream.write_through.get();
    if flushes {
        if !may_flush
            || write_shadowed(rt, this, stream)
            || !native_binary(rt, stream.buffer.get())
        {
            return None;
        }
        cold_path();
        return Some(write_print_flushing(rt, this, pieces));
    }
    if !stream.lock.is_free() || write_shadowed(rt, this, stream) {
        return None;
    }
    match pair_closed(rt, stream)? {
        Ok(false) => {}
        Ok(true) => {
            cold_path();
            return Some(Err(closed_error(rt)));
        }
        Err(raised) => {
            cold_path();
            return Some(Err(raised));
        }
    }
    let bound = pieces.bound();
    let mut pending = stream.pending.borrow_mut();
    let len = pending.len();
    // Every write stays below the flush threshold: no write flushes, as in the loop.
    if len
        .checked_add(bound)
        .is_none_or(|full| full >= stream.chunk_size.get())
    {
        return None;
    }
    let capacity = pending.capacity();
    if bound > capacity - len && pending.try_reserve(bound).is_err() {
        return None;
    }
    pieces.append_to(&mut pending);
    let grew = pending.capacity() != capacity;
    drop(pending);
    if grew && let Err(raised) = super::super::sync_payload::<Text>(rt, this) {
        return Some(Err(raised));
    }
    if stream.has_read.get() || stream.snapshot_valid.get() {
        clear_read(this);
    }
    Some(Ok(Value::NONE))
}

/// Whether `buffer` is an exact `FileIO`, or an exact `BufferedWriter` or `BufferedRandom`
/// over one, with no layer's instance dictionary shadowing `write` or `flush`: joining the
/// writes of one `print` is then visible only as fewer system calls, never to Python code.
fn native_binary(rt: &mut Rt, buffer: Value) -> bool {
    // SAFETY: installed methods receive the runtime embedded in a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let raw = if vm.is_registered_exact(buffer, &super::super::FILE_IO) {
        buffer
    } else if vm.is_registered_exact(buffer, &super::super::BUFFERED_WRITER)
        || vm.is_registered_exact(buffer, &super::super::BUFFERED_RANDOM)
    {
        match super::super::buffered::shutdown_children(buffer) {
            Some([raw, _]) if vm.is_registered_exact(raw, &super::super::FILE_IO) => raw,
            _ => return false,
        }
    } else {
        return false;
    };
    let unshadowed = |rt: &mut Rt, layer: Value| {
        let Some(attributes) = objects::attrs::existing_dict(rt, layer) else {
            return true;
        };
        ["write", "flush"].into_iter().all(|name| {
            intern::intern_static(rt, name)
                .is_ok_and(|key| objects::dict::lookup_fast(rt, attributes, key) == Some(None))
        })
    };
    unshadowed(rt, buffer) && (raw == buffer || unshadowed(rt, raw))
}

/// [`exact_write_print`] for a write-through or line-buffered wrapper, under its lock as
/// `write` runs: the pieces are appended, then flushed to the binary layer once when any
/// of their `write` calls would flush, and the buffer is flushed for a line break.
#[inline(never)]
fn write_print_flushing(
    rt: &mut Rt,
    this: Value,
    pieces: &crate::io::PrintPieces<'_>,
) -> PyResult<Value> {
    let args = [this];
    let mut roots = abi::RootRange::new(args.as_ptr(), args.len());
    // SAFETY: the receiver stays rooted while a flush may run Python that replaces the
    // stream it was loaded from, as for an ordinary method call.
    unsafe { rt.thread_mut().link_roots(&raw mut roots) };
    let result = guarded(rt, this, |rt| {
        open(rt, this)?;
        let stream = state(&this);
        if !stream.writable.get() {
            return Err(unsupported(rt, "not writable"));
        }
        let grew = {
            let mut pending = stream.pending.borrow_mut();
            let capacity = pending.capacity();
            if pending.try_reserve(pieces.bound()).is_err() {
                drop(pending);
                return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
            }
            pieces.append_to(&mut pending);
            pending.capacity() != capacity
        };
        if grew {
            super::super::sync_payload::<Text>(rt, this)?;
        }
        let line_flush = stream.line_buffering.get() && pieces.has_line_break();
        if stream.write_through.get()
            || line_flush
            || stream.pending.borrow().len() >= stream.chunk_size.get()
        {
            flush_pending(rt, this)?;
        }
        if line_flush {
            call_method(rt, stream.buffer.get(), "flush", &[])?;
        }
        clear_read(this);
        Ok(Value::NONE)
    });
    // SAFETY: args and roots stayed at fixed addresses throughout the write.
    unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
    result
}

/// Writes an ASCII compact string plan and a newline, without allocating a string.
pub fn exact_write_plan(
    rt: &mut Rt,
    this: Value,
    items: &[Value],
    values: &[Value],
) -> Option<PyResult<Value>> {
    // The layout runs no Python, so the sink stays as tested.
    let stream = pair_sink(rt, &this)?;
    let mut workspace = objects::format::AsciiPlan::empty();
    let plan = workspace.layout(rt, items, values)?;
    write_ascii_pair(rt, this, stream, plan.byte_len(), b"\n", |out| {
        // SAFETY: write_ascii_pair provides plan.byte_len() independent writable bytes
        // and the original plan and values remain live during this call.
        unsafe { plan.write(out) };
    })
}

/// Writes `first_len` bytes from `write_first`, then `end`, to `stream` (the text layer of
/// `this`, from [`pair_sink`]) as two `write` calls would.
#[inline]
fn write_ascii_pair(
    rt: &mut Rt,
    this: Value,
    stream: &Text,
    first_len: usize,
    end: &[u8],
    write_first: impl FnOnce(*mut u8),
) -> Option<PyResult<Value>> {
    let growth = first_len.checked_add(end.len())?;
    match pair_closed(rt, stream)? {
        Ok(false) => {}
        Ok(true) => {
            cold_path();
            return Some(Err(closed_error(rt)));
        }
        Err(raised) => {
            cold_path();
            return Some(Err(raised));
        }
    }
    let mut pending = stream.pending.borrow_mut();
    let len = pending.len();
    // Both fit below the flush threshold in the spare capacity: no flush, no accounting.
    if len
        .checked_add(growth)
        .is_some_and(|full| full < stream.chunk_size.get())
        && growth <= pending.capacity() - len
    {
        // SAFETY: the spare capacity holds growth bytes; the first writer and the
        // independent suffix initialize all of them.
        unsafe {
            let out = pending.as_mut_ptr().add(len);
            write_first(out);
            let tail = out.add(first_len);
            if let [byte] = *end {
                tail.write(byte);
            } else {
                core::ptr::copy_nonoverlapping(end.as_ptr(), tail, end.len());
            }
            pending.set_len(len + growth);
        }
        drop(pending);
        if stream.has_read.get() || stream.snapshot_valid.get() {
            clear_read(this);
        }
        return Some(Ok(Value::NONE));
    }
    drop(pending);
    write_ascii_pair_flushing(rt, this, stream, first_len, end, write_first)
}

/// [`write_ascii_pair`] when the pending bytes must grow or reach the flush threshold.
/// Declines before appending if a required flush could run Python.
#[inline(never)]
fn write_ascii_pair_flushing(
    rt: &mut Rt,
    this: Value,
    stream: &Text,
    first_len: usize,
    end: &[u8],
    write_first: impl FnOnce(*mut u8),
) -> Option<PyResult<Value>> {
    let growth = first_len + end.len();
    let mut pending = stream.pending.borrow_mut();
    let len = pending.len();
    let full_len = len.checked_add(growth)?;
    let chunk = stream.chunk_size.get();
    let flush_first = len + first_len >= chunk;
    let buffer = stream.buffer.get();
    let writer = if full_len >= chunk {
        if flush_first && end.len() >= chunk {
            return None;
        }
        let flushed = flushed_len(len, growth, end.len(), chunk);
        Some(native_flush(rt, stream, &buffer, flushed)?)
    } else {
        None
    };
    let append = if flush_first { first_len } else { growth };
    let capacity = pending.capacity();
    if append > capacity - len {
        pending.try_reserve(append).ok()?;
    }
    // SAFETY: the reservation provides append bytes. The first writer and the
    // independent suffix (if not flushed separately) initialize that entire region.
    unsafe {
        let out = pending.as_mut_ptr().add(len);
        write_first(out);
        if !flush_first {
            let tail = out.add(first_len);
            if let [byte] = *end {
                tail.write(byte);
            } else {
                core::ptr::copy_nonoverlapping(end.as_ptr(), tail, end.len());
            }
        }
        pending.set_len(len + append);
    }
    let grew = pending.capacity() != capacity;
    drop(pending);
    Some((|| {
        if grew {
            super::super::sync_payload::<Text>(rt, this)?;
        }
        if let Some(writer) = writer {
            flush_native(rt, this, stream, writer)?;
        }
        if stream.has_read.get() || stream.snapshot_valid.get() {
            clear_read(this);
        }
        // The two calls to write have separate chunk boundaries: when the first
        // caused a flush, the suffix is queued in the now-empty text layer.
        if flush_first && !end.is_empty() {
            let grew = {
                let mut pending = stream.pending.borrow_mut();
                let capacity = pending.capacity();
                if end.len() > capacity && pending.try_reserve(end.len()).is_err() {
                    drop(pending);
                    return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                }
                pending.extend_from_slice(end);
                pending.capacity() != capacity
            };
            if grew {
                super::super::sync_payload::<Text>(rt, this)?;
            }
        }
        Ok(Value::NONE)
    })())
}

/// `write` of ASCII text through the native path of [`write_ascii_pair`] with no suffix.
#[inline]
fn write_ascii(rt: &mut Rt, this: Value, input: Value) -> Option<PyResult<Value>> {
    let text = Gc::<string::Str>::downcast(input)?;
    if !string::is_ascii(text) {
        return None;
    }
    let units = string::narrow_units(&text)?;
    let stream = native::get::<Text>(&this)?;
    if !pair_ready(stream) {
        return None;
    }
    let written = write_ascii_pair(rt, this, stream, units.len(), b"", |out| {
        // SAFETY: write_ascii_pair provides units.len() independent writable bytes.
        unsafe { core::ptr::copy_nonoverlapping(units.as_ptr(), out, units.len()) };
    })?;
    Some(written.and_then(|_| int::from_i64(rt, units.len() as i64)))
}

fn write(rt: &mut Rt, this: Value, input: Value) -> PyResult<Value> {
    if let Some(result) = write_ascii(rt, this, input) {
        return result;
    }
    super::super::validate_payload::<Text>(rt, this)?;
    let Some(input_str) = Gc::<string::Str>::downcast(input) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("write() argument must be str, not {}", rt.type_name(input)),
        ));
    };
    guarded(rt, this, |rt| {
        open(rt, this)?;
        let stream = state(&this);
        if !stream.writable.get() {
            return Err(unsupported(rt, "not writable"));
        }
        let length = string::len(input_str);
        let replacement = stream.write_newline.get();
        let capacity = stream.pending.borrow().capacity();
        if !append_native(rt, stream, input_str, replacement)? {
            let translated =
                if replacement != b"\n" && string::code_points(input_str).any(|cp| cp == 10) {
                    let mut output = Vec::with_capacity(length);
                    for cp in string::code_points(input_str) {
                        if cp == 10 {
                            output.extend(replacement.iter().copied().map(u32::from));
                        } else {
                            output.push(cp);
                        }
                    }
                    string::from_code_points(rt, &output)?
                } else {
                    input
                };
            let encoded = call_method(rt, stream.encoder.get(), "encode", &[translated])?;
            let Some(encoded_bytes) = Gc::<bytes::Bytes>::downcast(encoded) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "encoder should return a bytes object, not '{}'",
                        rt.type_name(encoded)
                    ),
                ));
            };
            stream
                .pending
                .borrow_mut()
                .extend_from_slice(bytes::as_bytes(&encoded_bytes));
        }
        if capacity != stream.pending.borrow().capacity() {
            super::super::sync_payload::<Text>(rt, this)?;
        }
        let line_flush = stream.line_buffering.get()
            && string::code_points(input_str).any(|cp| matches!(cp, 10 | 13));
        if stream.write_through.get()
            || line_flush
            || stream.pending.borrow().len() >= stream.chunk_size.get()
        {
            flush_pending(rt, this)?;
        }
        if line_flush {
            call_method(rt, stream.buffer.get(), "flush", &[])?;
        }
        clear_read(this);
        let decoder = stream.decoder.get();
        if !decoder.is_none() {
            call_method(rt, decoder, "reset", &[])?;
        }
        int::from_i64(rt, length as i64)
    })
}

fn flush_impl(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = open(rt, this)?;
    state(&this).telling.set(state(&this).seekable.get());
    flush_pending(rt, this)?;
    call_method(rt, buffer, "flush", &[])
}

fn flush(rt: &mut Rt, this: Value) -> PyResult<Value> {
    guarded(rt, this, |rt| flush_impl(rt, this))
}

fn flush_stream(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // Internal stream operations honor a subclass's flush override. The public
    // flush method owns its own reentrancy guard, so release ours for dispatch.
    state(&this)
        .lock
        .unlocked(rt, |rt| call_method(rt, this, "flush", &[]))
}

fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    let closed = getattr(rt, buffer, "closed")?;
    if number::truthy(rt, closed)? {
        return Ok(Value::NONE);
    }
    guarded(rt, this, |rt| {
        let flush_result = flush_stream(rt, this);
        let flush_error = if flush_result.is_err() {
            rt.take_exception()
        } else {
            Value::NONE
        };
        let result = call_method(rt, buffer, "close", &[]);
        let close_error = if result.is_err() {
            rt.take_exception()
        } else {
            Value::NONE
        };
        let closed_result =
            getattr(rt, buffer, "closed").and_then(|value| number::truthy(rt, value));
        match closed_result {
            Ok(true) => super::super::mark_closed(rt, this),
            Ok(false) => {}
            Err(_) => rt.clear_exception(),
        }
        if !close_error.is_none() {
            if !flush_error.is_none() {
                let name = intern::intern_static(rt, "__context__")?;
                attribute::setattr(rt, close_error, name, flush_error)?;
            }
            return Err(rt.raise_value(close_error));
        }
        if !flush_error.is_none() {
            return Err(rt.raise_value(flush_error));
        }
        if super::super::marked_closed(rt, this) && !super::super::finalized(this) {
            withdraw_closed(rt, this, buffer)?;
        }
        result
    })
}

/// After a successful `close()`: withdraws the wrapper from finalization
/// ([`super::super::withdraw_over`]) when `IOBase`'s finalizer could only find it closed: its
/// `closed` is `TextIOWrapper`'s, which reads the buffer's, and the buffer stays closed until
/// reinitialized. Reinitializing the wrapper, or a native layer under it, registers it again.
fn withdraw_closed(rt: &mut Rt, this: Value, buffer: Value) -> PyResult<()> {
    let name = super::super::closed_name(rt)?;
    let native = super::super::ty(rt, &TEXT_IO_WRAPPER);
    if super::super::reads_native_closed(rt, this, name, native) {
        super::super::withdraw_over(rt, this, buffer)?;
    }
    Ok(())
}

/// For [`super::super::closed_until_reinit`]: the buffer under `this` and `TextIOWrapper`
/// when `this` is a ready wrapper marked closed by its `close()`.
pub(in crate::stdlib::io) fn inner_layer(rt: &mut Rt, this: Value) -> Option<(Value, Gc<Type>)> {
    let stream = native::get::<Text>(&this)?;
    if !stream.initialized.get() || stream.detached.get() || !super::super::marked_closed(rt, this)
    {
        return None;
    }
    let buffer = stream.buffer.get();
    Some((buffer, super::super::ty(rt, &TEXT_IO_WRAPPER)))
}

/// Whether `value` is a text wrapper.
pub(in crate::stdlib::io) fn is_wrapper(value: Value) -> bool {
    native::get::<Text>(&value).is_some()
}

/// The buffer of the text wrapper `value`, if it is one.
pub(in crate::stdlib::io) fn buffer_of(value: Value) -> Option<Value> {
    native::get::<Text>(&value).map(|stream| stream.buffer.get())
}

fn detach(rt: &mut Rt, this: Value) -> PyResult<Value> {
    guarded(rt, this, |rt| {
        let buffer = ready(rt, this)?;
        flush_stream(rt, this)?;
        state(&this).buffer.set(Value::NONE);
        state(&this).raw.set(Value::NONE);
        state(&this).detached.set(true);
        barrier(rt, this);
        Ok(buffer)
    })
}

fn reconfigure(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [encoding, errors, newline, line_buffering, write_through] = bind(
        rt,
        "reconfigure",
        args,
        names,
        [
            "encoding",
            "errors",
            "newline",
            "line_buffering",
            "write_through",
        ],
        0,
        0,
    )?;
    guarded(rt, this, |rt| {
        open(rt, this)?;
        let change_encoding = !encoding.is_missing() && !encoding.is_none();
        let change_errors = !errors.is_missing() && !errors.is_none();
        let change_newline = !newline.is_missing();
        if state(&this).has_read.get() && (change_encoding || change_errors || change_newline) {
            return Err(unsupported(
                rt,
                "It is not possible to set the encoding or newline of stream after the first read",
            ));
        }
        let encoding = if change_encoding {
            let value = validate_parameter(rt, encoding, "encoding")?;
            if Gc::<string::Str>::downcast(value)
                .expect("encoding")
                .to_string()
                == "locale"
            {
                crate::stdlib::locale::locale_encoding(rt)?
            } else {
                value
            }
        } else {
            state(&this).encoding.get()
        };
        let errors = if change_errors {
            validate_parameter(rt, errors, "errors")?
        } else if change_encoding {
            string::from_str(rt, "strict")?
        } else {
            state(&this).errors.get()
        };
        let newline = if change_newline {
            validate_newline(rt, newline)?
        } else {
            state(&this).newline.get()
        };
        let line_buffering = if line_buffering.is_missing() || line_buffering.is_none() {
            state(&this).line_buffering.get()
        } else {
            integer(rt, line_buffering)? != 0
        };
        let write_through = if write_through.is_missing() || write_through.is_none() {
            state(&this).write_through.get()
        } else {
            integer(rt, write_through)? != 0
        };
        flush_stream(rt, this)?;
        if change_encoding || change_errors || change_newline {
            setup_codecs(rt, this, encoding, errors, newline)?;
        }
        state(&this).line_buffering.set(line_buffering);
        state(&this).write_through.set(write_through);
        Ok(Value::NONE)
    })
}

/// The `buffer` getter (a getset in 3.15): uninitialized and detached wrappers raise.
fn buffer_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ready(rt, this)
}

fn encoding(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(state(&this).encoding.get())
}
fn errors(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !state(&this).initialized.get() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on uninitialized object"));
    }
    Ok(state(&this).errors.get())
}
fn line_buffering(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(&this).line_buffering.get()))
}
fn write_through(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(&this).write_through.get()))
}
fn finalizing(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(&this).finalizing.get()))
}
fn set_finalizing(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "cannot delete '_finalizing' attribute"));
    };
    let value = number::truthy(rt, value)?;
    state(&this).finalizing.set(value);
    Ok(())
}

fn chunk_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i128(rt, state(&this).chunk_size.get() as i128)
}
fn set_chunk_size(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "attribute '_CHUNK_SIZE' of '{}' objects cannot be deleted",
                rt.type_name(this)
            ),
        ));
    };
    let value = number::index_isize(rt, value, Some(Exc::OverflowError))?;
    if value <= 0 {
        return Err(rt.raise(Exc::ValueError, "a strictly positive integer is required"));
    }
    state(&this).chunk_size.set(value as usize);
    Ok(())
}

/// `closed`: a partially constructed wrapper reports `True` (3.15).
fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !state(&this).initialized.get() {
        return Ok(Value::TRUE);
    }
    let buffer = ready(rt, this)?;
    getattr(rt, buffer, "closed")
}

fn name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    getattr(rt, buffer, "name")
}

fn newlines(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ready(rt, this)?;
    let decoder = state(&this).decoder.get();
    if decoder.is_none() {
        return Ok(Value::NONE);
    }
    Ok(optional_attr(rt, decoder, "newlines")?.unwrap_or(Value::NONE))
}

fn readable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    call_method(rt, buffer, "readable", &[])
}
fn writable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    call_method(rt, buffer, "writable", &[])
}
fn seekable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    call_method(rt, buffer, "seekable", &[])
}
fn fileno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    call_method(rt, buffer, "fileno", &[])
}
fn isatty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = ready(rt, this)?;
    call_method(rt, buffer, "isatty", &[])
}

fn getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        // CPython names the type by `_PyType_Name` (no module).
        format!(
            "cannot pickle '{}' instances",
            super::super::short_type_name(rt, this)
        ),
    ))
}

fn representation(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !state(&this).initialized.get() {
        return Err(rt.raise(Exc::ValueError, "I/O operation on uninitialized object"));
    }
    rt.repr_guard(this, |rt| {
        let mut output = format!("<{}", rt.type_name(this));
        let name = match optional_attr(rt, this, "name") {
            Ok(name) => name,
            Err(_) if rt.catch(Exc::ValueError) => None,
            Err(error) => return Err(error),
        };
        if let Some(name) = name {
            let name = repr::repr(rt, name)?;
            output.push_str(" name=");
            output.push_str(&Gc::<string::Str>::downcast(name).expect("repr").to_string());
        }
        if let Some(mode) = optional_attr(rt, this, "mode")? {
            let mode = repr::repr(rt, mode)?;
            output.push_str(" mode=");
            output.push_str(&Gc::<string::Str>::downcast(mode).expect("repr").to_string());
        }
        let encoding = state(&this).encoding.get();
        let encoding = repr::repr(rt, encoding)?;
        output.push_str(" encoding=");
        output.push_str(
            &Gc::<string::Str>::downcast(encoding)
                .expect("repr")
                .to_string(),
        );
        output.push('>');
        string::from_str(rt, &output)
    })?
    .ok_or_else(|| {
        rt.raise(
            Exc::RuntimeError,
            format!("reentrant call inside {}.__repr__", rt.type_name(this)),
        )
    })
}

/// `TextIOWrapper`'s payload allocator: CPython's class inherits `object.__new__`.
pub(super) static ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(new));

pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", io_keywords!(Text, init)),
    MethodDef::method("__repr__", io_noargs!(Text, representation)),
    // Reading accounts storage growth where it happens (`read_chunk`, `flush_pending`).
    MethodDef::method("__next__", NativeFn::NoArgs(next)),
    MethodDef::method("__getstate__", io_noargs!(Text, getstate)),
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: read,
        },
    ),
    MethodDef::method(
        "readline",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: readline,
        },
    ),
    // `write` accounts pending-storage growth before calling Python.
    MethodDef::method("write", NativeFn::OneArg(write)),
    MethodDef::method("seek", io_positional!(Text, 1, 2, position::seek)),
    MethodDef::method("tell", io_noargs!(Text, position::tell)),
    MethodDef::method("truncate", io_positional!(Text, 0, 1, position::truncate)),
    MethodDef::method("reconfigure", io_keywords!(Text, reconfigure)),
    MethodDef::method("flush", io_noargs!(Text, flush)),
    MethodDef::method("close", io_noargs!(Text, close)),
    MethodDef::method("detach", io_noargs!(Text, detach)),
    MethodDef::method("fileno", io_noargs!(Text, fileno)),
    MethodDef::method("readable", io_noargs!(Text, readable)),
    MethodDef::method("writable", io_noargs!(Text, writable)),
    MethodDef::method("seekable", io_noargs!(Text, seekable)),
    MethodDef::method("isatty", io_noargs!(Text, isatty)),
    MethodDef::getter("buffer", io_get!(Text, buffer_get)),
    MethodDef::getter("encoding", io_get!(Text, encoding)),
    MethodDef::getter("errors", io_get!(Text, errors)),
    MethodDef::getter("name", io_get!(Text, name)),
    MethodDef::getter("closed", io_get!(Text, closed)),
    MethodDef::getter("newlines", io_get!(Text, newlines)),
    MethodDef::getter("line_buffering", io_get!(Text, line_buffering)),
    MethodDef::getter("write_through", io_get!(Text, write_through)),
    MethodDef::getset(
        "_finalizing",
        io_get!(Text, finalizing),
        io_set!(Text, set_finalizing),
    ),
    MethodDef::getset(
        "_CHUNK_SIZE",
        io_get!(Text, chunk_size),
        io_set!(Text, set_chunk_size),
    ),
];
