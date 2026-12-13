//! `_pickle.Unpickler`, its memo proxy and the `load`/`loads` machinery.

use core::cell::{Cell, RefCell};
use std::borrow::Cow;
use std::collections::HashMap;

use abi::Value;
use num_bigint::BigInt;
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, TypeFlags,
    attribute, buffer, bytes, container, descr, dict, instance, int, intern, list, number, set,
    string, tuple,
};
use vm::VmThread;

use super::{
    EXTENSION_CACHE, HIGHEST_PROTOCOL, IMPORT_MAPPING_2TO3, INVERTED_REGISTRY, LoadOptions,
    NAME_MAPPING_2TO3, UNPICKLER_MEMO_PROXY_TYPE, UNPICKLER_TYPE, UNPICKLING_ERROR, bind,
    call_method_named, load_options, raise_with_context, registered, repr_text, state, state_dict,
    unpickling_error,
};

/// `PREFETCH`: bytes requested from `peek()` when it is available.
const PREFETCH: usize = 8192 * 16;

/// `MIN_READ_BUF_SIZE`: the first chunk of a large read; later chunks double.
const MIN_READ_BUF_SIZE: usize = 1 << 20;

/// `MEMO_SIZE`: the memo array slots an unpickler starts with.
const MEMO_SIZE: usize = 32;
const SPARE_CAPACITY: usize = 16 * 1024;

thread_local! {
    static SPARE_STACK: Cell<Vec<Value>> = const { Cell::new(Vec::new()) };
    static SPARE_MEMO: Cell<Vec<Value>> = const { Cell::new(Vec::new()) };
}
/// The `BINFLOAT` opcode.
const BINFLOAT: u8 = b'G';
/// The `MEMOIZE` opcode.
const MEMOIZE: u8 = 0x94;

// Unpickler instance fields.
const READ: usize = 0;
const READLINE: usize = 1;
const READINTO: usize = 2;
const PEEK: usize = 3;
const BUFFERS: usize = 4;
const PERSISTENT_LOAD_ATTR: usize = 5;
const FIELDS: u16 = 6;

/// The unpickler's object stack, mark stack and memo, kept between `load` calls.
#[derive(Default)]
struct UnpicklerObject {
    stack: RefCell<Vec<Value>>,
    marks: RefCell<Vec<usize>>,
    /// Memo slots; `MISSING` marks an empty slot.
    memo: RefCell<Vec<Value>>,
    /// `memo_dict`: entries whose index is too sparse for the array (`index > 2 * memo_len`).
    memo_sparse: RefCell<HashMap<usize, Value>>,
    memo_len: Cell<usize>,
    input: RefCell<Vec<u8>>,
    next_read: Cell<usize>,
    prefetched: Cell<usize>,
    /// `frame_end`: where the current frame ends in `input`, `None` outside a frame.
    frame_end: Cell<Option<usize>>,
    encoding: RefCell<Cow<'static, str>>,
    errors: RefCell<Cow<'static, str>>,
    proto: Cell<u8>,
    fix_imports: Cell<bool>,
    running: Cell<bool>,
    initialized: Cell<bool>,
}

// SAFETY: the stack and memo Values are reported to the tracer; stores of heap references
// run the owner's write barrier. Borrows never span calls into Python, and dropping frees
// only Rust memory.
unsafe impl NativeObject for UnpicklerObject {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.values(&self.stack.borrow());
        tracer.values(&self.memo.borrow());
        for &value in self.memo_sparse.borrow().values() {
            tracer.value(value);
        }
    }

    fn external_bytes(&self) -> usize {
        (self.stack.borrow().capacity() + self.memo.borrow().capacity()) * size_of::<Value>()
            + self.input.borrow().capacity()
    }
}

fn payload(this: &Value) -> &UnpicklerObject {
    native::get::<UnpicklerObject>(this).expect("Unpickler payload")
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("Unpickler instance").get(index)
}

fn set_field(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("Unpickler instance")
        .set(rt, index, value);
}

fn barrier(rt: &Rt, this: Value) {
    if let Some(object) = objects::object_of(this) {
        rt.barrier_object(object);
    }
}

/// The bytes of a bytes-like object (`PyObject_GetBuffer(PyBUF_CONTIG_RO)`).
fn buffer_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
        return Ok(bytes::as_bytes(&data).to_vec());
    }
    buffer::with_contiguous_export(rt, value, |_, span| {
        // SAFETY: the export pins the span for the body, which only copies it.
        Ok(unsafe { &*span }.to_vec())
    })
}

fn calc_binsize(data: &[u8]) -> Option<usize> {
    let n = match *data {
        [a] => return Some(usize::from(a)),
        [a, b] => return Some(usize::from(u16::from_le_bytes([a, b]))),
        [a, b, c, d] => u64::from(u32::from_le_bytes([a, b, c, d])),
        [a, b, c, d, e, f, g, h] => u64::from_le_bytes([a, b, c, d, e, f, g, h]),
        _ => unreachable!("pickle size operand width"),
    };
    isize::try_from(n).ok().map(|n| n as usize)
}

/// `calc_binint`: unsigned for one and two bytes, signed for four.
fn calc_binint(data: &[u8]) -> i64 {
    match *data {
        [a] => i64::from(a),
        [a, b] => i64::from(u16::from_le_bytes([a, b])),
        [a, b, c, d] => i64::from(i32::from_le_bytes([a, b, c, d])),
        _ => unreachable!("pickle integer operand width"),
    }
}

/// A complete, callback-free immediate opcode and its successor in the current
/// input frame. Anything else stays with the full dispatcher.
fn small_atom(input: &[u8]) -> Option<(Value, &[u8])> {
    let (n, tail) = match input {
        [b'K', a, tail @ ..] => (i64::from(*a), tail),
        [b'M', a, b, tail @ ..] => (i64::from(u16::from_le_bytes([*a, *b])), tail),
        [b'J', a, b, c, d, tail @ ..] => (i64::from(i32::from_le_bytes([*a, *b, *c, *d])), tail),
        [b'G', b0, b1, b2, b3, b4, b5, b6, b7, tail @ ..] => {
            return Some((
                Value::from_f64(f64::from_be_bytes([
                    *b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7,
                ])),
                tail,
            ));
        }
        [b'N', tail @ ..] => return Some((Value::NONE, tail)),
        [0x88, tail @ ..] => return Some((Value::TRUE, tail)),
        [0x89, tail @ ..] => return Some((Value::FALSE, tail)),
        _ => return None,
    };
    Some((Value::int(n).expect("i32 fits an immediate int"), tail))
}

/// One `load` in progress.
struct Load<'a> {
    this: Value,
    /// The payload of `this`, which the caller keeps rooted for the load.
    state: &'a UnpicklerObject,
    input: Cow<'a, [u8]>,
    next: usize,
    prefetched: usize,
    /// CPython's `frame_end`: reads stop here while a frame is open (PEP 3154); its
    /// `input_len` is this or, outside a frame, `input.len()` ([`Load::input_len`]).
    frame_end: Option<usize>,
    read: Option<Value>,
    readline: Option<Value>,
    readinto: Option<Value>,
    peek: Option<Value>,
    buffers: Option<Value>,
    /// The `persistent_load` to call; `None` for the default, which only raises.
    persistent_hook: Option<Value>,
    encoding: Cow<'static, str>,
    errors: Cow<'static, str>,
}

impl Load<'_> {
    #[inline(always)]
    const fn state(&self) -> &UnpicklerObject {
        self.state
    }

    fn underflow(&self, rt: &mut Rt) -> Raised {
        let message = if self.state().marks.borrow().is_empty() {
            "unpickling stack underflow"
        } else {
            "unexpected MARK found"
        };
        unpickling_error(rt, message)
    }

    fn fence(&self) -> usize {
        self.state().marks.borrow().last().copied().unwrap_or(0)
    }

    fn len(&self) -> usize {
        self.state().stack.borrow().len()
    }

    fn push(&self, rt: &Rt, value: Value) {
        self.state().stack.borrow_mut().push(value);
        if value.is_heap() {
            barrier(rt, self.this);
        }
    }

    fn pop(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.len() <= self.fence() {
            return Err(self.underflow(rt));
        }
        Ok(self
            .state()
            .stack
            .borrow_mut()
            .pop()
            .expect("checked length"))
    }

    fn top(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.len() <= self.fence() {
            return Err(self.underflow(rt));
        }
        Ok(*self.state().stack.borrow().last().expect("checked length"))
    }

    fn at(&self, index: usize) -> Value {
        self.state().stack.borrow()[index]
    }

    fn truncate(&self, length: usize) {
        self.state().stack.borrow_mut().truncate(length);
    }

    /// `Pdata_poptuple`.
    fn pop_tuple(&self, rt: &mut Rt, start: usize) -> PyResult<Value> {
        if start < self.fence() {
            return Err(self.underflow(rt));
        }
        // The items stay traced on the stack, which does not change while the tuple is
        // allocated, until the tuple holds them.
        let result = tuple::from_slice(rt, &self.state().stack.borrow()[start..])?;
        self.truncate(start);
        Ok(result)
    }

    /// `Pdata_poplist`.
    fn pop_list(&self, rt: &mut Rt, start: usize) -> PyResult<Value> {
        // As in `pop_tuple`.
        let result = list::from_slice(rt, &self.state().stack.borrow()[start..])?;
        self.truncate(start);
        Ok(result)
    }

    /// `marker`.
    fn marker(&self, rt: &mut Rt) -> PyResult<usize> {
        match self.state().marks.borrow_mut().pop() {
            Some(mark) => Ok(mark),
            None => Err(unpickling_error(rt, "could not find MARK")),
        }
    }

    fn truncated(rt: &mut Rt) -> Raised {
        unpickling_error(rt, "pickle data was truncated")
    }

    /// CPython's `input_len`: the end of the readable input, capped at the current frame's
    /// end while one is open.
    fn input_len(&self) -> usize {
        match self.frame_end {
            Some(end) => end,
            None => self.input.len(),
        }
    }

    /// `_Unpickler_LeaveFrame`: a read reached the end of the current frame. With `straddle`
    /// it crosses the frame boundary (PEP 3154) and fails; otherwise the frame ends
    /// (`_Unpickler_EndFrame`).
    fn leave_frame(&mut self, rt: &mut Rt, straddle: bool) -> PyResult<()> {
        if straddle {
            return Err(unpickling_error(rt, "pickle exhausted before end of frame"));
        }
        self.frame_end = None;
        Ok(())
    }

    /// `_Unpickler_SetStringInput`.
    fn set_input(&mut self, rt: &mut Rt, data: Value) -> PyResult<usize> {
        self.input = Cow::Owned(buffer_bytes(rt, data)?);
        self.next = 0;
        self.prefetched = self.input.len();
        self.frame_end = None;
        Ok(self.input.len())
    }

    /// `_Unpickler_SkipConsumed`.
    fn skip_consumed(&mut self, rt: &mut Rt) -> PyResult<()> {
        let consumed = self.next.saturating_sub(self.prefetched);
        if self.next <= self.prefetched || consumed == 0 {
            return Ok(());
        }
        let count = int::from_i64(rt, consumed as i64)?;
        rt.call(self.read.expect("file input"), &[count])?;
        self.prefetched = self.next;
        Ok(())
    }

    /// `_Unpickler_ReadFromFile`; `None` reads a whole line.
    fn read_from_file(&mut self, rt: &mut Rt, count: Option<usize>) -> PyResult<usize> {
        self.skip_consumed(rt)?;
        let data = match count {
            None => rt.call(self.readline.expect("file input"), &[])?,
            Some(count) => {
                if let Some(peek) = self.peek.filter(|_| count < PREFETCH) {
                    let size = int::from_i64(rt, PREFETCH as i64)?;
                    match rt.call(peek, &[size]) {
                        Ok(data) => {
                            let read = self.set_input(rt, data)?;
                            self.prefetched = 0;
                            if count <= read {
                                return Ok(count);
                            }
                        }
                        Err(_) if rt.catch(Exc::NotImplementedError) => self.peek = None,
                        Err(raised) => return Err(raised),
                    }
                }
                // Read at most `MIN_READ_BUF_SIZE` first and then double, so a huge count
                // in a truncated pickle never allocates much more than the file holds.
                let mut size = count.min(MIN_READ_BUF_SIZE);
                let first = int::from_i64(rt, size as i64)?;
                let first = rt.call(self.read.expect("file input"), &[first])?;
                if size == count {
                    first
                } else {
                    let mut data = buffer_bytes(rt, first)?;
                    while size < count {
                        let previous = size;
                        size += size.min(count - size);
                        data.resize(previous, 0);
                        self.read_file_exact(rt, size - previous, &mut data)?;
                    }
                    self.input = Cow::Owned(data);
                    self.next = 0;
                    self.prefetched = self.input.len();
                    self.frame_end = None;
                    return Ok(self.input.len());
                }
            }
        };
        self.set_input(rt, data)
    }

    /// `_Unpickler_Read`: the start of `count` bytes in `self.input`.
    #[inline]
    fn read(&mut self, rt: &mut Rt, count: usize) -> PyResult<usize> {
        if count <= self.input_len() - self.next {
            let start = self.next;
            self.next += count;
            return Ok(start);
        }
        self.read_slow(rt, count)
    }

    #[cold]
    fn read_slow(&mut self, rt: &mut Rt, count: usize) -> PyResult<usize> {
        if self.next > isize::MAX as usize - count {
            return Err(unpickling_error(
                rt,
                "read would overflow (invalid bytecode)",
            ));
        }
        if let Some(end) = self.frame_end {
            self.leave_frame(rt, self.next < end)?;
            // The frame ended; the read may now be satisfied from the buffer.
            if count <= self.input.len() - self.next {
                let start = self.next;
                self.next += count;
                return Ok(start);
            }
        }
        if self.read.is_none() {
            return Err(Self::truncated(rt));
        }
        let read = self.read_from_file(rt, Some(count))?;
        if read < count {
            return Err(Self::truncated(rt));
        }
        self.next = count;
        Ok(0)
    }

    /// `_Unpickler_ReadInto`: `count` payload bytes, possibly straight from the file, read
    /// in chunks that start at `MIN_READ_BUF_SIZE` and double (`load_counted_binbytes`).
    fn read_into(&mut self, rt: &mut Rt, count: usize) -> PyResult<Vec<u8>> {
        let mut data = Vec::new();
        let mut size = count.min(MIN_READ_BUF_SIZE);
        let mut previous = 0;
        loop {
            self.read_chunk(rt, size - previous, &mut data)?;
            if size >= count {
                return Ok(data);
            }
            previous = size;
            size += size.min(count - size);
        }
    }

    /// One `_Unpickler_ReadInto` call: appends `count` bytes to `data`, from the input buffer
    /// first and then from the file.
    fn read_chunk(&mut self, rt: &mut Rt, count: usize, data: &mut Vec<u8>) -> PyResult<()> {
        let in_buffer = self.input_len() - self.next;
        let available = in_buffer.min(count);
        data.extend_from_slice(&self.input[self.next..self.next + available]);
        self.next += available;
        let mut missing = count - available;
        if missing == 0 {
            return Ok(());
        }
        if self.frame_end.is_some() {
            // Frame data consumed above means the read crosses the frame boundary.
            self.leave_frame(rt, in_buffer > 0)?;
            let available = (self.input.len() - self.next).min(missing);
            data.extend_from_slice(&self.input[self.next..self.next + available]);
            self.next += available;
            missing -= available;
            if missing == 0 {
                return Ok(());
            }
        }
        if self.read.is_none() {
            return Err(Self::truncated(rt));
        }
        self.skip_consumed(rt)?;
        self.read_file_exact(rt, missing, data)
    }

    /// `_Unpickler_ReadIntoFromFile`: appends exactly `missing` bytes read from the file with
    /// `readinto()` (or `read()` without it) to `data`; fewer is a truncated pickle.
    fn read_file_exact(&self, rt: &mut Rt, missing: usize, data: &mut Vec<u8>) -> PyResult<()> {
        let size = int::from_i64(rt, missing as i64)?;
        if let Some(readinto) = self.readinto {
            let bytearray_type = rt.ty(BuiltinType::ByteArray).value(rt);
            let target = rt.call(bytearray_type, &[size])?;
            let view = buffer::memoryview(rt, target)?;
            let read = rt.call(readinto, &[view])?;
            let read = number::index_isize(rt, read, Some(Exc::OverflowError))?;
            if read < 0 {
                return Err(rt.raise(Exc::ValueError, "readinto() returned negative size"));
            }
            if (read as usize) < missing {
                return Err(Self::truncated(rt));
            }
            data.extend(buffer_bytes(rt, target)?);
        } else {
            let chunk = rt.call(self.read.expect("file input"), &[size])?;
            let Some(chunk) = Gc::<bytes::Bytes>::downcast(chunk) else {
                let type_repr = rt.type_of(chunk).value(rt);
                let message = format!(
                    "read() returned non-bytes object ({})",
                    repr_text(rt, type_repr)?
                );
                return Err(rt.raise(Exc::ValueError, message));
            };
            let chunk = bytes::as_bytes(&chunk);
            if chunk.len() < missing {
                return Err(Self::truncated(rt));
            }
            data.extend_from_slice(&chunk[..missing]);
        }
        Ok(())
    }

    /// `_Unpickler_Readline`: the line including its newline.
    fn readline(&mut self, rt: &mut Rt) -> PyResult<Vec<u8>> {
        loop {
            if let Some(offset) = self.input[self.next..self.input_len()]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let line = self.input[self.next..=(self.next + offset)].to_vec();
                self.next += offset + 1;
                return Ok(line);
            }
            let Some(end) = self.frame_end else {
                break;
            };
            // The frame ends here; the line continues past its end.
            self.leave_frame(rt, self.next < end)?;
        }
        if self.read.is_none() {
            return Err(Self::truncated(rt));
        }
        let read = self.read_from_file(rt, None)?;
        if read == 0 || self.input[read - 1] != b'\n' {
            return Err(Self::truncated(rt));
        }
        self.next = read;
        Ok(self.input[..read].to_vec())
    }

    fn bytes_at(&self, start: usize, count: usize) -> &[u8] {
        &self.input[start..start + count]
    }

    /// `_Unpickler_MemoGet`: the array first, then the sparse entries; a sparse entry whose
    /// index the array now covers moves into the array.
    fn memo_get(&self, index: usize) -> Option<Value> {
        let data = self.state();
        let slot = data.memo.borrow().get(index).copied();
        match slot {
            Some(value) if !value.is_missing() => Some(value),
            Some(_) => {
                let value = data.memo_sparse.borrow_mut().remove(&index)?;
                data.memo.borrow_mut()[index] = value;
                Some(value)
            }
            None => data.memo_sparse.borrow().get(&index).copied(),
        }
    }

    fn memo_put(&self, rt: &Rt, index: usize, value: Value) {
        memo_put(rt, self.this, self.state, index, value);
    }

    fn memo_missing(rt: &mut Rt, index: isize) -> Raised {
        unpickling_error(rt, &format!("Memo value not found at index {index}"))
    }

    fn line_text(rt: &mut Rt, line: &[u8]) -> PyResult<String> {
        String::from_utf8(line.to_vec())
            .map_err(|_| rt.raise(Exc::ValueError, "could not convert string to int"))
    }

    fn load_int(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let text = Self::line_text(rt, &line)?;
        let digits = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let digits = digits.strip_suffix('\n').unwrap_or(digits);
        let value = match digits.parse::<i64>() {
            // Only the exact spellings `00` and `01` are booleans (`I+0`, `I 0` are ints).
            Ok(value) if line.len() == 3 && line[0] == b'0' && matches!(line[1], b'0' | b'1') => {
                Value::from_bool(value == 1)
            }
            Ok(value) => int::from_i64(rt, value)?,
            Err(_) => {
                let points: Vec<u32> = text.chars().map(u32::from).collect();
                if let Ok(value) = int::parse(rt, &points, 10) {
                    value
                } else {
                    rt.clear_exception();
                    return Err(rt.raise(Exc::ValueError, "could not convert string to int"));
                }
            }
        };
        self.push(rt, value);
        Ok(())
    }

    fn load_binint(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let start = self.read(rt, size)?;
        let value = calc_binint(self.bytes_at(start, size));
        self.push_atom(rt, Value::int(value).expect("i32 fits an immediate int"))
    }

    fn load_long(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let mut digits = &line[..line.len() - 1];
        if digits.last() == Some(&b'L') {
            digits = &digits[..digits.len() - 1];
        }
        let points: Vec<u32> = digits.iter().map(|&byte| u32::from(byte)).collect();
        let value = int::parse(rt, &points, 10)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_counted_long(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let start = self.read(rt, size)?;
        let count = calc_binint(self.bytes_at(start, size));
        if count < 0 {
            return Err(unpickling_error(rt, "LONG pickle has negative byte count"));
        }
        let value = if count == 0 {
            Value::int(0).expect("zero")
        } else {
            let count = count as usize;
            let start = self.read(rt, count)?;
            let big = BigInt::from_signed_bytes_le(self.bytes_at(start, count));
            int::from_big(rt, big)?
        };
        self.push(rt, value);
        Ok(())
    }

    fn load_float(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let text = core::str::from_utf8(&line[..line.len() - 1]).ok();
        let Some(number) = text.and_then(|text| text.parse::<f64>().ok()) else {
            return Err(rt.raise(Exc::ValueError, "could not convert string to float"));
        };
        self.push(rt, Value::from_f64(number));
        Ok(())
    }

    /// `load_binfloat`, which also takes the `BINFLOAT`s that directly follow in the buffer
    /// (a list of floats) without a dispatch each: the same reads, one stack borrow.
    fn load_binfloat(&mut self, rt: &mut Rt) -> PyResult<()> {
        let start = self.read(rt, 8)?;
        let data: [u8; 8] = self.input[start..start + 8].try_into().expect("eight bytes");
        let tail = &self.input[self.next..self.input_len()];
        let (words, _) = tail.as_chunks::<9>();
        let count = words.iter().position(|word| word[0] != BINFLOAT).unwrap_or(words.len());
        // An entire marked batch going into an exact list needs neither the
        // object stack nor its subsequent memcpy. Respect nested MARK fences
        // and don't look past the frame, even when the next buffer has APPENDS.
        if tail.get(9 * count) == Some(&b'e') && let Some(list) = self.marked_list() {
            self.state.marks.borrow_mut().pop();
            let result = list::extend_floats(rt, list, count + 1, |i| {
                if i == 0 {
                    f64::from_be_bytes(data)
                } else {
                    let [_, payload @ ..] = words[i - 1];
                    f64::from_be_bytes(payload)
                }
            });
            self.next += 9 * count + 1;
            return result;
        }
        let mut stack = self.state.stack.borrow_mut();
        stack.reserve(1 + count);
        stack.push(Value::from_f64(f64::from_be_bytes(data)));
        stack.extend(words[..count].iter().map(|word| {
            let [_, payload @ ..] = *word;
            Value::from_f64(f64::from_be_bytes(payload))
        }));
        self.next += 9 * count;
        Ok(())
    }

    /// The exact list below the last MARK when the batch has no prior items.
    fn marked_list(&self) -> Option<Gc<list::List>> {
        let marks = self.state.marks.borrow();
        let (&mark, outer) = marks.split_last()?;
        let stack = self.state.stack.borrow();
        if stack.len() != mark || mark <= outer.last().copied().unwrap_or(0) {
            return None;
        }
        Gc::<list::List>::exact(stack[mark - 1])
    }

    /// Decodes a Python 2 `str` payload with the unpickler's encoding (or keeps bytes).
    fn decode_python2(&self, rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
        if self.encoding == "bytes" {
            return bytes::from_bytes(rt, data);
        }
        let encoding = string::from_str(rt, &self.encoding)?;
        let errors = string::from_str(rt, &self.errors)?;
        bytes::decode(rt, data, encoding, errors)
    }

    fn load_string(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        let length = line.len() - 1;
        if !(length >= 2 && line[0] == line[length - 1] && (line[0] == b'\'' || line[0] == b'"')) {
            return Err(unpickling_error(
                rt,
                "the STRING opcode argument must be quoted",
            ));
        }
        let body = bytes::from_bytes(rt, &line[1..length - 1])?;
        let codecs = rt.import_module("codecs")?;
        let key = intern::intern_static(rt, "escape_decode")?;
        let escape_decode = attribute::getattr(rt, codecs, key)?;
        let decoded = rt.call(escape_decode, &[body])?;
        let decoded = tuple::item(Gc::<tuple::Tuple>::downcast(decoded).expect("pair"), 0);
        let data = buffer_bytes(rt, decoded)?;
        let value = self.decode_python2(rt, &data)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_counted_binstring(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let start = self.read(rt, size)?;
        let count = calc_binint(self.bytes_at(start, size));
        if count < 0 {
            return Err(unpickling_error(
                rt,
                "BINSTRING pickle has negative byte count",
            ));
        }
        let count = count as usize;
        let start = self.read(rt, count)?;
        let data = self.bytes_at(start, count).to_vec();
        let value = self.decode_python2(rt, &data)?;
        self.push(rt, value);
        Ok(())
    }

    fn counted_size(&mut self, rt: &mut Rt, size: usize, what: &str) -> PyResult<usize> {
        let start = self.read(rt, size)?;
        calc_binsize(self.bytes_at(start, size)).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                format!(
                    "{what} exceeds system's maximum size of {} bytes",
                    isize::MAX
                ),
            )
        })
    }

    fn load_counted_binbytes(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let count = self.counted_size(rt, size, "BINBYTES")?;
        // A payload already in the input buffer is copied once, into the result.
        let value = if count <= self.input_len() - self.next {
            let start = self.read(rt, count)?;
            bytes::from_bytes(rt, self.bytes_at(start, count))?
        } else {
            let data = self.read_into(rt, count)?;
            bytes::from_bytes(rt, &data)?
        };
        self.push(rt, value);
        Ok(())
    }

    fn load_counted_bytearray(&mut self, rt: &mut Rt) -> PyResult<()> {
        let count = self.counted_size(rt, 8, "BYTEARRAY8")?;
        let data = self.read_into(rt, count)?;
        let contents = bytes::from_bytes(rt, &data)?;
        let bytearray_type = rt.ty(BuiltinType::ByteArray).value(rt);
        let value = rt.call(bytearray_type, &[contents])?;
        self.push(rt, value);
        Ok(())
    }

    fn load_next_buffer(&self, rt: &mut Rt) -> PyResult<()> {
        let Some(buffers) = self.buffers else {
            return Err(unpickling_error(
                rt,
                "pickle stream refers to out-of-band data but no *buffers* argument was given",
            ));
        };
        let Some(value) = container::next(rt, buffers)? else {
            return Err(unpickling_error(rt, "not enough out-of-band buffers"));
        };
        self.push(rt, value);
        Ok(())
    }

    fn load_readonly_buffer(&self, rt: &mut Rt) -> PyResult<()> {
        let object = self.top(rt)?;
        let view = buffer::memoryview(rt, object)?;
        let key = intern::intern_static(rt, "readonly")?;
        let readonly = attribute::getattr(rt, view, key)?;
        if !number::truthy(rt, readonly)? {
            let readonly_view = call_method_named(rt, view, "toreadonly", &[])?;
            let length = self.len();
            self.state().stack.borrow_mut()[length - 1] = readonly_view;
            barrier(rt, self.this);
        }
        Ok(())
    }

    fn load_unicode(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.is_empty() {
            return Err(Self::truncated(rt));
        }
        let encoding = intern::intern_static(rt, "raw_unicode_escape")?;
        let value = bytes::decode(rt, &line[..line.len() - 1], encoding, Value::MISSING)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_counted_binunicode(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let count = self.counted_size(rt, size, "BINUNICODE")?;
        let start = self.read(rt, count)?;
        let data = self.bytes_at(start, count);
        let value = if let Ok(text) = core::str::from_utf8(data) {
            string::from_str(rt, text)?
        } else {
            let data = data.to_vec();
            let encoding = intern::intern_static(rt, "utf-8")?;
            let errors = intern::intern_static(rt, "surrogatepass")?;
            bytes::decode(rt, &data, encoding, errors)?
        };
        if self.next < self.input_len() && self.input[self.next] == MEMOIZE {
            self.next += 1;
            self.state.stack.borrow_mut().push(value);
            self.memo_put(rt, self.state.memo_len.get(), value);
        } else {
            self.push(rt, value);
        }
        Ok(())
    }

    fn load_counted_tuple(&mut self, rt: &mut Rt, count: usize) -> PyResult<()> {
        let length = self.len();
        if length < count {
            return Err(self.underflow(rt));
        }
        let value = self.pop_tuple(rt, length - count)?;
        self.push_tuple(rt, value);
        Ok(())
    }

    /// When an integer or memo reference is the last operand of TUPLE1/2/3, it
    /// can go straight into the tuple instead of onto and off the object stack.
    fn push_atom(&mut self, rt: &mut Rt, value: Value) -> PyResult<()> {
        // Keep up to one small tuple's worth of adjacent atoms in native
        // registers/stack slots. The first can be a rooted memo reference;
        // the others are all immediate. No callback or file refill here.
        let end = self.input_len();
        let mut tail = &self.input[self.next..end];
        let mut items = [value; 3];
        let mut count = 1;
        while count < items.len() && let Some((atom, next)) = small_atom(tail) {
            items[count] = atom;
            count += 1;
            tail = next;
        }
        self.next = end - tail.len();

        if let Some(&opcode @ 0x85..=0x87) = tail.first() {
            let width = usize::from(opcode - 0x84);
            if width == count {
                self.next += 1;
                let tuple = tuple::from_slice(rt, &items[..count])?;
                self.push_tuple(rt, tuple);
                return Ok(());
            }
            if let Some(prefix) = width.checked_sub(count)
                && let Some(start) = self.len().checked_sub(prefix)
                && start >= self.fence()
            {
                self.next += 1;
                items.copy_within(..count, prefix);
                items[..prefix].copy_from_slice(&self.state.stack.borrow()[start..]);
                let tuple = tuple::from_slice(rt, &items[..width])?;
                self.truncate(start);
                self.push_tuple(rt, tuple);
                return Ok(());
            }
        }
        self.state.stack.borrow_mut().extend_from_slice(&items[..count]);
        if value.is_heap() {
            barrier(rt, self.this);
        }
        Ok(())
    }

    fn push_tuple(&mut self, rt: &Rt, value: Value) {
        // Protocol 4+ follows a nonempty tuple with MEMOIZE. We already know its
        // top-of-stack operand. Only consume the opcode if it is in this input frame.
        if self.next < self.input_len() && self.input[self.next] == MEMOIZE {
            self.next += 1;
            self.state.stack.borrow_mut().push(value);
            // Both edges belong to the unpickler. No Python/GC allocation intervenes;
            // the memo store's whole-object barrier covers the new stack edge too.
            self.memo_put(rt, self.state.memo_len.get(), value);
        } else {
            self.push(rt, value);
        }
    }

    fn load_tuple(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        let value = self.pop_tuple(rt, mark)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_list(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        let value = self.pop_list(rt, mark)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_dict(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        let end = self.len();
        let result = dict::new(rt)?;
        if (end - mark) % 2 != 0 {
            return Err(unpickling_error(rt, "odd number of items for DICT"));
        }
        let mapping = Gc::<dict::Dict>::downcast(result).expect("dict");
        let mut index = mark;
        while index + 1 < end {
            let (key, value) = (self.at(index), self.at(index + 1));
            dict::setitem(rt, mapping, key, value)?;
            index += 2;
        }
        self.truncate(mark);
        self.push(rt, result);
        Ok(())
    }

    fn load_frozenset(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        let items = self.pop_tuple(rt, mark)?;
        let frozenset_type = rt.ty(BuiltinType::FrozenSet).value(rt);
        let value = rt.call(frozenset_type, &[items])?;
        self.push(rt, value);
        Ok(())
    }

    /// `instantiate`: `cls.__new__(cls)` for argument-less classes without
    /// `__getinitargs__`, else `cls(*args)`.
    fn instantiate(rt: &mut Rt, class: Value, args: Value) -> PyResult<Value> {
        let arguments = Gc::<tuple::Tuple>::downcast(args).expect("tuple");
        if tuple::len(arguments) == 0 && Gc::<Type>::downcast(class).is_some() {
            let key = intern::intern_static(rt, "__getinitargs__")?;
            if attribute::getattr_opt(rt, class, key)?.is_none() {
                return call_method_named(rt, class, "__new__", &[class]);
            }
        }
        rt.call(class, tuple::as_slice(&arguments))
    }

    fn load_obj(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        if self.len() < mark + 1 {
            return Err(self.underflow(rt));
        }
        let args = self.pop_tuple(rt, mark + 1)?;
        let class = self.pop(rt)?;
        let value = Self::instantiate(rt, class, args)?;
        self.push(rt, value);
        Ok(())
    }

    fn ascii_line(rt: &mut Rt, line: &[u8]) -> PyResult<Value> {
        let encoding = intern::intern_static(rt, "ascii")?;
        bytes::decode(rt, &line[..line.len() - 1], encoding, Value::MISSING)
    }

    fn utf8_line(rt: &mut Rt, line: &[u8]) -> PyResult<Value> {
        let encoding = intern::intern_static(rt, "utf-8")?;
        bytes::decode(rt, &line[..line.len() - 1], encoding, Value::MISSING)
    }

    fn find_class(&self, rt: &mut Rt, module: Value, name: Value) -> PyResult<Value> {
        call_method_named(rt, self.this, "find_class", &[module, name])
    }

    fn load_inst(&mut self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let module = Self::ascii_line(rt, &line)?;
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let name = Self::ascii_line(rt, &line)?;
        let class = self.find_class(rt, module, name)?;
        let args = self.pop_tuple(rt, mark)?;
        let value = Self::instantiate(rt, class, args)?;
        self.push(rt, value);
        Ok(())
    }

    fn newobj_error(rt: &mut Rt, template: &str, use_kwargs: bool, argument: Value) -> Raised {
        let opcode = if use_kwargs { "NEWOBJ_EX" } else { "NEWOBJ" };
        let message = template.replacen("{op}", opcode, 1).replacen(
            "{type}",
            &rt.type_name(argument).to_string(),
            1,
        );
        unpickling_error(rt, &message)
    }

    fn load_newobj(&self, rt: &mut Rt, use_kwargs: bool) -> PyResult<()> {
        let kwargs = if use_kwargs {
            Some(self.pop(rt)?)
        } else {
            None
        };
        let args = self.pop(rt)?;
        let class = self.pop(rt)?;
        let Some(class_type) = Gc::<Type>::downcast(class) else {
            return Err(Self::newobj_error(
                rt,
                "{op} class argument must be a type, not {type}",
                use_kwargs,
                class,
            ));
        };
        if class_type.slot(Slot::New).is_none() {
            return Err(Self::newobj_error(
                rt,
                "{op} class argument '{type}' doesn't have __new__",
                use_kwargs,
                class,
            ));
        }
        let Some(arguments) = Gc::<tuple::Tuple>::downcast(args) else {
            return Err(Self::newobj_error(
                rt,
                "{op} args argument must be a tuple, not {type}",
                use_kwargs,
                args,
            ));
        };
        if let Some(kwargs) = kwargs
            && Gc::<dict::Dict>::downcast(kwargs).is_none()
        {
            return Err(Self::newobj_error(
                rt,
                "{op} kwargs argument must be a dict, not {type}",
                use_kwargs,
                kwargs,
            ));
        }
        let new_key = intern::intern_static(rt, "__new__")?;
        let new = attribute::getattr(rt, class, new_key)?;
        let mut call_args = vec![class];
        call_args.extend_from_slice(tuple::as_slice(&arguments));
        let mut names = Vec::new();
        if let Some(mapping) = kwargs.and_then(Gc::<dict::Dict>::downcast) {
            let mut cursor = 0;
            while let Some((key, value)) = dict::next_item(mapping, &mut cursor) {
                names.push(key);
                call_args.push(value);
            }
        }
        let kwnames = if names.is_empty() {
            Value::NONE
        } else {
            tuple::from_slice(rt, &names)?
        };
        let call_args = tuple::from_slice(rt, &call_args)?;
        let call_tuple = Gc::<tuple::Tuple>::downcast(call_args).expect("tuple");
        let value = rt.call_kw(new, tuple::as_slice(&call_tuple), kwnames)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_global(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let module = Self::utf8_line(rt, &line)?;
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let name = Self::utf8_line(rt, &line)?;
        let value = self.find_class(rt, module, name)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_stack_global(&self, rt: &mut Rt) -> PyResult<()> {
        let name = self.pop(rt)?;
        let module = self.pop(rt)?;
        if !rt.is_exact(module, BuiltinType::Str) || !rt.is_exact(name, BuiltinType::Str) {
            return Err(unpickling_error(rt, "STACK_GLOBAL requires str"));
        }
        let value = self.find_class(rt, module, name)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_persid(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.is_empty() {
            return Err(Self::truncated(rt));
        }
        let pid = match Self::ascii_line(rt, &line) {
            Ok(pid) => pid,
            Err(raised) => {
                if rt.pending_matches(Exc::UnicodeDecodeError) {
                    rt.clear_exception();
                    return Err(unpickling_error(
                        rt,
                        "persistent IDs in protocol 0 must be ASCII strings",
                    ));
                }
                return Err(raised);
            }
        };
        let value = self.persistent_load(rt, pid)?;
        self.push(rt, value);
        Ok(())
    }

    /// Calls `persistent_load(pid)`.
    fn persistent_load(&self, rt: &mut Rt, pid: Value) -> PyResult<Value> {
        match self.persistent_hook {
            Some(hook) => rt.call(hook, &[pid]),
            None => Err(no_persistent_load(rt)),
        }
    }

    fn load_binpersid(&self, rt: &mut Rt) -> PyResult<()> {
        let pid = self.pop(rt)?;
        let value = self.persistent_load(rt, pid)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_pop(&self, rt: &mut Rt) -> PyResult<()> {
        let length = self.len();
        let top_mark = self.state().marks.borrow().last().copied();
        if top_mark == Some(length) {
            self.state().marks.borrow_mut().pop();
        } else if length <= self.fence() {
            return Err(self.underflow(rt));
        } else {
            self.truncate(length - 1);
        }
        Ok(())
    }

    fn load_pop_mark(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        self.truncate(mark);
        Ok(())
    }

    fn load_dup(&self, rt: &mut Rt) -> PyResult<()> {
        let value = self.top(rt)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_get(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let points: Vec<u32> = line.iter().map(|&byte| u32::from(byte)).collect();
        let key = int::parse(rt, &points, 10)?;
        let index = number::index_isize(rt, key, Some(Exc::OverflowError))?;
        let Some(value) = usize::try_from(index)
            .ok()
            .and_then(|index| self.memo_get(index))
        else {
            return Err(Self::memo_missing(rt, index));
        };
        self.push(rt, value);
        Ok(())
    }

    fn load_binget(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let start = self.read(rt, size)?;
        let index = calc_binsize(self.bytes_at(start, size)).expect("small index");
        let Some(value) = self.memo_get(index) else {
            return Err(Self::memo_missing(rt, index as isize));
        };
        self.push_atom(rt, value)
    }

    fn load_extension(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let start = self.read(rt, size)?;
        let code = calc_binint(self.bytes_at(start, size));
        if code <= 0 {
            return Err(unpickling_error(rt, "EXT specifies code <= 0"));
        }
        let code_value = int::from_i64(rt, code)?;
        let cache = state_dict(rt, &EXTENSION_CACHE);
        if let Some(value) = dict::lookup(rt, cache, code_value)? {
            self.push(rt, value);
            return Ok(());
        }
        let registry = state_dict(rt, &INVERTED_REGISTRY);
        let Some(pair) = dict::lookup(rt, registry, code_value)? else {
            return Err(rt.raise(
                Exc::ValueError,
                format!("unregistered extension code {code}"),
            ));
        };
        let names = Gc::<tuple::Tuple>::downcast(pair)
            .filter(|pair| tuple::len(*pair) == 2)
            .map(|pair| (tuple::item(pair, 0), tuple::item(pair, 1)))
            .filter(|&(module, name)| {
                Gc::<string::Str>::downcast(module).is_some()
                    && Gc::<string::Str>::downcast(name).is_some()
            });
        let Some((module, name)) = names else {
            return Err(rt.raise(
                Exc::ValueError,
                format!("_inverted_registry[{code}] isn't a 2-tuple of strings"),
            ));
        };
        let value = self.find_class(rt, module, name)?;
        dict::setitem(rt, cache, code_value, value)?;
        self.push(rt, value);
        Ok(())
    }

    fn load_put(&mut self, rt: &mut Rt) -> PyResult<()> {
        let line = self.readline(rt)?;
        if line.len() < 2 {
            return Err(Self::truncated(rt));
        }
        let value = self.top(rt)?;
        let points: Vec<u32> = line.iter().map(|&byte| u32::from(byte)).collect();
        let key = int::parse(rt, &points, 10)?;
        let index = number::index_isize(rt, key, Some(Exc::OverflowError))?;
        if index < 0 {
            return Err(rt.raise(Exc::ValueError, "negative PUT argument"));
        }
        self.memo_put(rt, index as usize, value);
        Ok(())
    }

    fn load_binput(&mut self, rt: &mut Rt, size: usize) -> PyResult<()> {
        let start = self.read(rt, size)?;
        let value = self.top(rt)?;
        let Some(index) = calc_binsize(self.bytes_at(start, size)) else {
            return Err(rt.raise(Exc::ValueError, "negative LONG_BINPUT argument"));
        };
        self.memo_put(rt, index, value);
        Ok(())
    }

    fn load_memoize(&self, rt: &mut Rt) -> PyResult<()> {
        let value = self.top(rt)?;
        let index = self.state().memo_len.get();
        self.memo_put(rt, index, value);
        Ok(())
    }

    /// `do_append`.
    /// `do_append`: no shortcut for an empty slice, so a target without `extend`/`append`
    /// fails even when there is nothing to add.
    fn do_append(&self, rt: &mut Rt, mark: usize) -> PyResult<()> {
        let length = self.len();
        if mark > length || mark <= self.fence() {
            return Err(self.underflow(rt));
        }
        let target = self.at(mark - 1);
        if let Some(items) = Gc::<list::List>::exact(target) {
            // `Pdata_poplist` plus `list.extend` without the temporary list: the stack is
            // traced and does not change while the list grows.
            let result = list::extend_from_slice(rt, items, &self.state().stack.borrow()[mark..]);
            self.truncate(mark);
            return result;
        }
        let key = intern::intern_static(rt, "extend")?;
        if let Some(extend) = attribute::getattr_opt(rt, target, key)? {
            let slice = self.pop_list(rt, mark)?;
            rt.call(extend, &[slice])?;
            return Ok(());
        }
        let key = intern::intern_static(rt, "append")?;
        let append = attribute::getattr(rt, target, key)?;
        for index in mark..length {
            let value = self.at(index);
            if let Err(raised) = rt.call(append, &[value]) {
                self.truncate(mark);
                return Err(raised);
            }
        }
        self.truncate(mark);
        Ok(())
    }

    fn load_append(&self, rt: &mut Rt) -> PyResult<()> {
        let length = self.len();
        if length == 0 || length - 1 <= self.fence() {
            return Err(self.underflow(rt));
        }
        self.do_append(rt, length - 1)
    }

    fn load_appends(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        self.do_append(rt, mark)
    }

    /// `do_setitems`.
    fn do_setitems(&self, rt: &mut Rt, mark: usize) -> PyResult<()> {
        let length = self.len();
        if mark > length || mark <= self.fence() {
            return Err(self.underflow(rt));
        }
        if length == mark {
            return Ok(());
        }
        if (length - mark) % 2 != 0 {
            return Err(unpickling_error(rt, "odd number of items for SETITEMS"));
        }
        let target = self.at(mark - 1);
        let mut result = Ok(());
        let mut index = mark;
        if let Some(mapping) = Gc::<dict::Dict>::exact(target) {
            while index + 1 < length {
                let (key, value) = (self.at(index), self.at(index + 1));
                if let Err(raised) = dict::setitem(rt, mapping, key, value) {
                    result = Err(raised);
                    break;
                }
                index += 2;
            }
        } else {
            while index + 1 < length {
                let (key, value) = (self.at(index), self.at(index + 1));
                if let Err(raised) = container::setitem(rt, target, key, value) {
                    result = Err(raised);
                    break;
                }
                index += 2;
            }
        }
        self.truncate(mark);
        result
    }

    fn load_setitem(&self, rt: &mut Rt) -> PyResult<()> {
        let length = self.len();
        if length < 2 {
            return Err(self.underflow(rt));
        }
        self.do_setitems(rt, length - 2)
    }

    fn load_setitems(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        self.do_setitems(rt, mark)
    }

    fn load_additems(&self, rt: &mut Rt) -> PyResult<()> {
        let mark = self.marker(rt)?;
        let length = self.len();
        if mark > length || mark <= self.fence() {
            return Err(self.underflow(rt));
        }
        let target = self.at(mark - 1);
        if let Some(target_set) = Gc::<set::Set>::downcast(target) {
            let items = self.pop_tuple(rt, mark)?;
            return set::update(rt, target_set, items);
        }
        let key = intern::intern_static(rt, "add")?;
        let add = attribute::getattr(rt, target, key)?;
        for index in mark..length {
            let item = self.at(index);
            if let Err(raised) = rt.call(add, &[item]) {
                self.truncate(mark);
                return Err(raised);
            }
        }
        self.truncate(mark);
        Ok(())
    }

    fn load_build(&self, rt: &mut Rt) -> PyResult<()> {
        if self.len() < self.fence() + 2 {
            return Err(self.underflow(rt));
        }
        let state_value = self.pop(rt)?;
        let instance = self.at(self.len() - 1);
        let key = intern::intern_static(rt, "__setstate__")?;
        if let Some(setstate) = attribute::getattr_opt(rt, instance, key)? {
            rt.call(setstate, &[state_value])?;
            return Ok(());
        }
        let (state_value, slot_state) = match Gc::<tuple::Tuple>::downcast(state_value) {
            Some(pair) if tuple::len(pair) == 2 => {
                (tuple::item(pair, 0), Some(tuple::item(pair, 1)))
            }
            _ => (state_value, None),
        };
        if !state_value.is_none() {
            let Some(mapping) = Gc::<dict::Dict>::downcast(state_value) else {
                return Err(unpickling_error(rt, "state is not a dictionary"));
            };
            let key = intern::intern_static(rt, "__dict__")?;
            let namespace = attribute::getattr(rt, instance, key)?;
            let mut cursor = 0;
            while let Some((mut key, value)) = dict::next_item(mapping, &mut cursor) {
                if let Some(text) = Gc::<string::Str>::exact(key) {
                    key = intern::intern(rt, text)?;
                }
                container::setitem(rt, namespace, key, value)?;
            }
        }
        if let Some(slot_state) = slot_state {
            let Some(mapping) = Gc::<dict::Dict>::downcast(slot_state) else {
                return Err(unpickling_error(rt, "slot state is not a dictionary"));
            };
            let mut cursor = 0;
            while let Some((key, value)) = dict::next_item(mapping, &mut cursor) {
                attribute::setattr(rt, instance, key, value)?;
            }
        }
        Ok(())
    }

    fn load_mark(&self) {
        let length = self.len();
        self.state().marks.borrow_mut().push(length);
    }

    fn load_reduce(&self, rt: &mut Rt) -> PyResult<()> {
        let args = self.pop(rt)?;
        let callable = self.pop(rt)?;
        let Some(arguments) = Gc::<tuple::Tuple>::downcast(args) else {
            return Err(rt.raise(Exc::TypeError, "argument list must be a tuple"));
        };
        let value = rt.call(callable, tuple::as_slice(&arguments))?;
        self.push(rt, value);
        Ok(())
    }

    fn load_proto(&mut self, rt: &mut Rt) -> PyResult<()> {
        let start = self.read(rt, 1)?;
        let proto = self.input[start];
        if i64::from(proto) <= HIGHEST_PROTOCOL {
            self.state().proto.set(proto);
            return Ok(());
        }
        Err(rt.raise(
            Exc::ValueError,
            format!("unsupported pickle protocol: {proto}"),
        ))
    }

    fn load_frame(&mut self, rt: &mut Rt) -> PyResult<()> {
        let start = self.read(rt, 8)?;
        let Some(length) = calc_binsize(self.bytes_at(start, 8)) else {
            return Err(rt.raise(
                Exc::OverflowError,
                format!(
                    "FRAME length exceeds system's maximum of {} bytes",
                    isize::MAX
                ),
            ));
        };
        // A new frame must not begin before the current one ends (PEP 3154); its header
        // may lie at the tail of the current frame if it drains it.
        if let Some(end) = self.frame_end {
            if self.next < end {
                return Err(unpickling_error(
                    rt,
                    "beginning of a new frame before end of current frame",
                ));
            }
            self.frame_end = None;
        }
        self.read(rt, length)?;
        self.next -= length;
        // Reads stop at the frame's end until it is fully read.
        self.frame_end = Some(self.next + length);
        Ok(())
    }

    fn dispatch(&mut self, rt: &mut Rt, opcode: u8) -> PyResult<bool> {
        match opcode {
            b'N' => self.push(rt, Value::NONE),
            b'J' => self.load_binint(rt, 4)?,
            b'K' => self.load_binint(rt, 1)?,
            b'M' => self.load_binint(rt, 2)?,
            b'I' => self.load_int(rt)?,
            b'L' => self.load_long(rt)?,
            0x8a => self.load_counted_long(rt, 1)?,
            0x8b => self.load_counted_long(rt, 4)?,
            b'F' => self.load_float(rt)?,
            b'G' => self.load_binfloat(rt)?,
            b'C' => self.load_counted_binbytes(rt, 1)?,
            b'B' => self.load_counted_binbytes(rt, 4)?,
            0x8e => self.load_counted_binbytes(rt, 8)?,
            0x96 => self.load_counted_bytearray(rt)?,
            0x97 => self.load_next_buffer(rt)?,
            0x98 => self.load_readonly_buffer(rt)?,
            b'U' => self.load_counted_binstring(rt, 1)?,
            b'T' => self.load_counted_binstring(rt, 4)?,
            b'S' => self.load_string(rt)?,
            b'V' => self.load_unicode(rt)?,
            0x8c => self.load_counted_binunicode(rt, 1)?,
            b'X' => self.load_counted_binunicode(rt, 4)?,
            0x8d => self.load_counted_binunicode(rt, 8)?,
            b')' => self.load_counted_tuple(rt, 0)?,
            0x85 => self.load_counted_tuple(rt, 1)?,
            0x86 => self.load_counted_tuple(rt, 2)?,
            0x87 => self.load_counted_tuple(rt, 3)?,
            b't' => self.load_tuple(rt)?,
            b']' => {
                let value = list::from_slice(rt, &[])?;
                self.push(rt, value);
            }
            b'l' => self.load_list(rt)?,
            b'}' => {
                let value = dict::new(rt)?;
                self.push(rt, value);
            }
            b'd' => self.load_dict(rt)?,
            0x8f => {
                let value = set::new(rt)?;
                self.push(rt, value);
            }
            0x90 => self.load_additems(rt)?,
            0x91 => self.load_frozenset(rt)?,
            b'o' => self.load_obj(rt)?,
            b'i' => self.load_inst(rt)?,
            0x81 => self.load_newobj(rt, false)?,
            0x92 => self.load_newobj(rt, true)?,
            b'c' => self.load_global(rt)?,
            0x93 => self.load_stack_global(rt)?,
            b'a' => self.load_append(rt)?,
            b'e' => self.load_appends(rt)?,
            b'b' => self.load_build(rt)?,
            b'2' => self.load_dup(rt)?,
            b'h' => self.load_binget(rt, 1)?,
            b'j' => self.load_binget(rt, 4)?,
            b'g' => self.load_get(rt)?,
            b'(' => self.load_mark(),
            b'q' => self.load_binput(rt, 1)?,
            b'r' => self.load_binput(rt, 4)?,
            b'p' => self.load_put(rt)?,
            MEMOIZE => self.load_memoize(rt)?,
            b'0' => self.load_pop(rt)?,
            b'1' => self.load_pop_mark(rt)?,
            b's' => self.load_setitem(rt)?,
            b'u' => self.load_setitems(rt)?,
            b'P' => self.load_persid(rt)?,
            b'Q' => self.load_binpersid(rt)?,
            b'R' => self.load_reduce(rt)?,
            0x80 => self.load_proto(rt)?,
            0x95 => self.load_frame(rt)?,
            0x82 => self.load_extension(rt, 1)?,
            0x83 => self.load_extension(rt, 2)?,
            0x84 => self.load_extension(rt, 4)?,
            0x88 => self.push(rt, Value::TRUE),
            0x89 => self.push(rt, Value::FALSE),
            b'.' => return Ok(false),
            other => {
                let message = if (0x20..=0x7e).contains(&other) && other != b'\'' && other != b'\\'
                {
                    format!("invalid load key, '{}'.", char::from(other))
                } else {
                    format!("invalid load key, '\\x{other:02x}'.")
                };
                return Err(unpickling_error(rt, &message));
            }
        }
        Ok(true)
    }

    /// `load`.
    fn run(&mut self, rt: &mut Rt) -> PyResult<Value> {
        {
            let data = self.state();
            data.marks.borrow_mut().clear();
            data.stack.borrow_mut().clear();
        }
        self.state().proto.set(0);
        loop {
            let start = match self.read(rt, 1) {
                Ok(start) => start,
                Err(raised) => {
                    let class = state(rt, &UNPICKLING_ERROR);
                    let matches = Gc::<Type>::downcast(class).is_some_and(|class| {
                        let pending = rt.exception_value();
                        objects::mro::is_subtype(rt.type_of(pending), class)
                    });
                    if matches {
                        rt.clear_exception();
                        return Err(rt.raise(Exc::EOFError, "Ran out of input"));
                    }
                    return Err(raised);
                }
            };
            let opcode = self.input[start];
            if !self.dispatch(rt, opcode)? {
                break;
            }
        }
        self.skip_consumed(rt)?;
        self.pop(rt)
    }

    /// Saves the input position for the next `load` on the same unpickler.
    fn store(self) {
        let data = self.state;
        let Cow::Owned(input) = self.input else {
            unreachable!("only file input is stored between loads");
        };
        *data.input.borrow_mut() = input;
        data.next_read.set(self.next);
        data.prefetched.set(self.prefetched);
        data.frame_end.set(self.frame_end);
    }
}

/// `_Unpickler_MemoPut`.
fn memo_put(rt: &Rt, this: Value, data: &UnpicklerObject, index: usize, value: Value) {
    {
        let mut memo = data.memo.borrow_mut();
        if index >= memo.len() && index > data.memo_len.get() * 2 {
            // CPython keeps keys too sparse for the array in `memo_dict`; they do not count
            // towards `memo_len`.
            data.memo_sparse.borrow_mut().insert(index, value);
            drop(memo);
            if value.is_heap() {
                barrier(rt, this);
            }
            return;
        }
        if index >= memo.len() {
            memo.resize((index * 2).max(index + 1), Value::MISSING);
        }
        if memo[index].is_missing() {
            data.memo_len.set(data.memo_len.get() + 1);
        }
        memo[index] = value;
    }
    if value.is_heap() {
        barrier(rt, this);
    }
}

/// The input of `_pickle.load` (a file) or `_pickle.loads` (a bytes-like object).
pub(super) enum Source {
    /// A file object with `read` and `readline`.
    File(Value),
    /// A bytes-like object.
    Data(Value),
}

/// `_Unpickler_SetInputStream`.
fn set_input_stream(rt: &mut Rt, this: Value, file: Value) -> PyResult<()> {
    let mut found = [None; 4];
    for (slot, name) in found
        .iter_mut()
        .zip(["peek", "readinto", "read", "readline"])
    {
        let key = intern::intern_static(rt, name)?;
        *slot = attribute::getattr_opt(rt, file, key)?;
    }
    let [peek, readinto, read, readline] = found;
    let (Some(read), Some(readline)) = (read, readline) else {
        return Err(rt.raise(
            Exc::TypeError,
            "file must have 'read' and 'readline' attributes",
        ));
    };
    set_field(rt, this, READ, read);
    set_field(rt, this, READLINE, readline);
    set_field(rt, this, READINTO, readinto.unwrap_or(Value::NONE));
    set_field(rt, this, PEEK, peek.unwrap_or(Value::NONE));
    Ok(())
}

/// Applies `encoding`, `errors`, `buffers` and `fix_imports`.
fn configure(rt: &mut Rt, this: Value, options: LoadOptions) -> PyResult<()> {
    let buffers = if options.buffers.is_missing() || options.buffers.is_none() {
        Value::NONE
    } else {
        container::iter(rt, options.buffers)?
    };
    set_field(rt, this, BUFFERS, buffers);
    let data = payload(&this);
    *data.encoding.borrow_mut() = options.encoding;
    *data.errors.borrow_mut() = options.errors;
    data.fix_imports.set(options.fix_imports);
    data.stack.borrow_mut().clear();
    data.marks.borrow_mut().clear();
    let mut memo = data.memo.borrow_mut();
    memo.clear();
    memo.resize(MEMO_SIZE, Value::MISSING);
    data.memo_sparse.borrow_mut().clear();
    data.memo_len.set(0);
    data.proto.set(0);
    data.initialized.set(true);
    Ok(())
}

fn optional(value: Value) -> Option<Value> {
    (!value.is_none() && !value.is_missing()).then_some(value)
}

/// Runs `load` on an initialised unpickler.
fn run_load(rt: &mut Rt, this: Value, input: Option<Cow<'_, [u8]>>) -> PyResult<Value> {
    // An exact `Unpickler` without an assigned `persistent_load` has the default method,
    // which only raises: skip binding it for every load.
    let persistent_load = if rt.type_of(this) == registered(rt, &UNPICKLER_TYPE)
        && field(rt, this, PERSISTENT_LOAD_ATTR).is_missing()
    {
        None
    } else {
        let key = intern::intern_static(rt, "persistent_load")?;
        Some(attribute::getattr(rt, this, key)?)
    };
    let data = payload(&this);
    let file = input.is_none();
    let prefetched = input.as_ref().map_or_else(|| data.prefetched.get(), |input| input.len());
    let mut load = Load {
        this,
        state: data,
        input: input.unwrap_or_else(|| Cow::Owned(data.input.take())),
        next: data.next_read.get(),
        prefetched,
        frame_end: data.frame_end.get(),
        read: optional(field(rt, this, READ)),
        readline: optional(field(rt, this, READLINE)),
        readinto: optional(field(rt, this, READINTO)),
        peek: optional(field(rt, this, PEEK)),
        buffers: optional(field(rt, this, BUFFERS)),
        persistent_hook: persistent_load,
        encoding: if file { data.encoding.borrow().clone() } else { data.encoding.take() },
        errors: if file { data.errors.borrow().clone() } else { data.errors.take() },
    };
    let result = load.run(rt);
    if file {
        load.store();
    }
    result
}

fn allocate(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    let unpickler = native::alloc(rt, class, UnpicklerObject::default())?;
    for index in [READ, READLINE, READINTO, PEEK, BUFFERS] {
        set_field(rt, unpickler, index, Value::NONE);
    }
    set_field(rt, unpickler, PERSISTENT_LOAD_ATTR, Value::MISSING);
    Ok(unpickler)
}

/// `_pickle.load` and `_pickle.loads`.
pub(super) fn load_function(rt: &mut Rt, source: Source, options: LoadOptions) -> PyResult<Value> {
    let class = registered(rt, &UNPICKLER_TYPE);
    let this = allocate(rt, class)?;
    match source {
        Source::File(file) => {
            set_input_stream(rt, this, file)?;
            configure(rt, this, options)?;
            run_load(rt, this, None)
        }
        Source::Data(data) => abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, data);
            roots.set(1, this);
            let immutable = Gc::<bytes::Bytes>::downcast(data);
            let input = match &immutable {
                Some(data) => Cow::Borrowed(bytes::as_bytes(data)),
                None => Cow::Owned(buffer_bytes(rt, data)?),
            };
            let state = payload(&this);
            *state.stack.borrow_mut() = SPARE_STACK.take();
            *state.memo.borrow_mut() = SPARE_MEMO.take();
            let result = configure(rt, this, options)
                .and_then(|()| run_load(rt, this, Some(input)));
            for (buffer, spare) in [(&state.stack, &SPARE_STACK), (&state.memo, &SPARE_MEMO)] {
                let mut buffer = buffer.take();
                if buffer.capacity() <= SPARE_CAPACITY {
                    buffer.clear();
                    spare.set(buffer);
                }
            }
            result
        }),
    }
}

fn unpickler_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    allocate(rt, class)
}

fn unpickler_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "Unpickler";
    let [file, fix_imports, encoding, errors, buffers] = bind(
        rt,
        NAME,
        ["file", "fix_imports", "encoding", "errors", "buffers"],
        0,
        1,
        1,
        args,
        kwnames,
    )?;
    let options = load_options(rt, NAME, [fix_imports, encoding, errors, buffers])?;
    if payload(&this).running.get() {
        return Err(rt.raise(Exc::RuntimeError, "Unpickler object is already used"));
    }
    set_input_stream(rt, this, file)?;
    {
        let data = payload(&this);
        data.input.borrow_mut().clear();
        data.next_read.set(0);
        data.prefetched.set(0);
        data.frame_end.set(None);
    }
    configure(rt, this, options)?;
    Ok(Value::NONE)
}

fn unpickler_load(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !payload(&this).initialized.get() {
        let message = format!(
            "Unpickler.__init__() was not called by {}.__init__()",
            rt.type_name(this)
        );
        return Err(unpickling_error(rt, &message));
    }
    let data = payload(&this);
    if data.running.get() {
        return Err(rt.raise(Exc::RuntimeError, "Unpickler object is already used"));
    }
    data.running.set(true);
    let result = run_load(rt, this, None);
    payload(&this).running.set(false);
    result
}

fn unpickler_find_class(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (mut module_name, mut global_name) = (args[0], args[1]);
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, "pickle.find_class", &[module_name, global_name])?;
    let data = payload(&this);
    if data.proto.get() < 3 && data.fix_imports.get() {
        let key = tuple::from_slice(rt, &[module_name, global_name])?;
        let names = state_dict(rt, &NAME_MAPPING_2TO3);
        if let Some(item) = dict::lookup(rt, names, key)? {
            let pair = Gc::<tuple::Tuple>::downcast(item).filter(|pair| tuple::len(*pair) == 2);
            let Some(pair) = pair else {
                return Err(rt.raise(
                    Exc::RuntimeError,
                    format!(
                        "_compat_pickle.NAME_MAPPING values should be 2-tuples, not {}",
                        rt.type_name(item)
                    ),
                ));
            };
            let (module, name) = (tuple::item(pair, 0), tuple::item(pair, 1));
            if Gc::<string::Str>::downcast(module).is_none()
                || Gc::<string::Str>::downcast(name).is_none()
            {
                return Err(rt.raise(
                    Exc::RuntimeError,
                    format!(
                        "_compat_pickle.NAME_MAPPING values should be pairs of str, not ({}, {})",
                        rt.type_name(module),
                        rt.type_name(name)
                    ),
                ));
            }
            module_name = module;
            global_name = name;
        } else {
            let imports = state_dict(rt, &IMPORT_MAPPING_2TO3);
            if let Some(item) = dict::lookup(rt, imports, module_name)? {
                if Gc::<string::Str>::downcast(item).is_none() {
                    return Err(rt.raise(
                        Exc::RuntimeError,
                        format!(
                            "_compat_pickle.IMPORT_MAPPING values should be strings, not {}",
                            rt.type_name(item)
                        ),
                    ));
                }
                module_name = item;
            }
        }
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let module = vm::import::import_module(unsafe { VmThread::from_rt(rt) }, module_name)?;
    if payload(&this).proto.get() >= 4 {
        let Some(text) = Gc::<string::Str>::downcast(global_name) else {
            return attribute::getattr(rt, module, global_name);
        };
        let points: Vec<u32> = string::code_points(text).collect();
        let parts: Vec<&[u32]> = points.split(|&point| point == u32::from(b'.')).collect();
        let mut object = module;
        for part in &parts {
            let name = string::from_code_points(rt, part)?;
            match attribute::getattr(rt, object, name) {
                Ok(next) => object = next,
                Err(raised) => {
                    if parts.len() > 1 {
                        let context = rt.take_exception();
                        let message = format!(
                            "Can't resolve path {} on module {}",
                            repr_text(rt, global_name)?,
                            repr_text(rt, module_name)?
                        );
                        let class = rt.ty(BuiltinType::AttributeError).value(rt);
                        return Err(raise_with_context(rt, class, &message, context));
                    }
                    return Err(raised);
                }
            }
        }
        return Ok(object);
    }
    attribute::getattr(rt, module, global_name)
}

static PERSISTENT_LOAD: MethodDef =
    MethodDef::method("persistent_load", NativeFn::OneArg(default_persistent_load))
        .with_doc("persistent_load($self, pid, /)\n--\n\n");

fn default_persistent_load(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(no_persistent_load(rt))
}

fn no_persistent_load(rt: &mut Rt) -> Raised {
    unpickling_error(
        rt,
        "A load persistent id instruction was encountered, but no persistent_load function was specified.",
    )
}

fn get_persistent_load(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let assigned = field(rt, this, PERSISTENT_LOAD_ATTR);
    if !assigned.is_missing() {
        return Ok(assigned);
    }
    descr::new_native_function(rt, &PERSISTENT_LOAD, this)
}

fn set_persistent_load(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set_field(
        rt,
        this,
        PERSISTENT_LOAD_ATTR,
        value.unwrap_or(Value::MISSING),
    );
    Ok(())
}

fn unpickler_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = payload(&this);
    let size = 200
        + data.memo.borrow().capacity() * 8
        + data.marks.borrow().capacity() * 8
        + data.encoding.borrow().len()
        + data.errors.borrow().len()
        + 2;
    int::from_i64(rt, size as i64)
}

fn get_memo(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = registered(rt, &UNPICKLER_MEMO_PROXY_TYPE);
    let proxy = instance::new(rt, class)?;
    rt.fields(proxy).expect("memo proxy").set(rt, 0, this);
    Ok(proxy)
}

fn set_memo(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "attribute deletion is not supported"));
    };
    if rt.type_of(value) == registered(rt, &UNPICKLER_MEMO_PROXY_TYPE) {
        let source = rt.fields(value).expect("memo proxy").get(0);
        // Like CPython, the copy keeps this unpickler's `memo_len`.
        let copy = payload(&source).memo.borrow().clone();
        *payload(&this).memo.borrow_mut() = copy;
        barrier(rt, this);
        return Ok(());
    }
    let Some(mapping) = Gc::<dict::Dict>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "'memo' attribute must be an UnpicklerMemoProxy object or dict, not {}",
                rt.type_name(value)
            ),
        ));
    };
    // CPython's `Unpickler_set_memo` validates every key while storing the items into the
    // *current* memo, then installs a fresh empty memo sized like the dict: assigning a dict
    // leaves no entries behind, and `memo_len` keeps the stores' increments.
    let size = dict::len(mapping);
    let mut cursor = 0;
    while let Some((key, item)) = dict::next_item(mapping, &mut cursor) {
        if !rt.has_type_flags(key, TypeFlags::INT_SUBCLASS) {
            return Err(rt.raise(Exc::TypeError, "memo key must be integers"));
        }
        let index = number::index_isize(rt, key, Some(Exc::OverflowError))?;
        if index < 0 {
            return Err(rt.raise(Exc::ValueError, "memo key must be positive integers."));
        }
        memo_put(rt, this, payload(&this), index as usize, item);
    }
    *payload(&this).memo.borrow_mut() = vec![Value::MISSING; size];
    Ok(())
}

fn proxy_unpickler(rt: &Rt, this: Value) -> Value {
    rt.fields(this).expect("memo proxy").get(0)
}

fn proxy_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let unpickler = proxy_unpickler(rt, this);
    let data = payload(&unpickler);
    let size = data.memo.borrow().len();
    *data.memo.borrow_mut() = vec![Value::MISSING; size];
    data.memo_sparse.borrow_mut().clear();
    data.memo_len.set(0);
    Ok(Value::NONE)
}

fn proxy_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let unpickler = proxy_unpickler(rt, this);
    let result = dict::new(rt)?;
    let mapping = Gc::<dict::Dict>::downcast(result).expect("dict");
    let mut index = 0;
    loop {
        let value = {
            let memo = payload(&unpickler).memo.borrow();
            match memo.get(index) {
                Some(&value) => value,
                None => break,
            }
        };
        if !value.is_missing() {
            let key = int::from_i64(rt, index as i64)?;
            dict::setitem(rt, mapping, key, value)?;
        }
        index += 1;
    }
    Ok(result)
}

fn proxy_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let contents = proxy_copy(rt, this)?;
    let dict_type = rt.ty(BuiltinType::Dict).value(rt);
    let arguments = tuple::from_slice(rt, &[contents])?;
    tuple::from_slice(rt, &[dict_type, arguments])
}

static UNPICKLER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(unpickler_new)),
    MethodDef::method("__init__", NativeFn::Keywords(unpickler_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("load", NativeFn::NoArgs(unpickler_load)).with_doc(
        "load($self, /)\n--\n\nLoad a pickle.\n\nRead a pickled object representation from the open file object given\nin the constructor, and return the reconstituted object hierarchy\nspecified therein.",
    ),
    MethodDef::method(
        "find_class",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: unpickler_find_class,
        },
    )
    .with_doc(
        "find_class($self, module_name, global_name, /)\n--\n\nReturn an object from a specified module.\n\nIf necessary, the module will be imported. Subclasses may override\nthis method (e.g. to restrict unpickling of arbitrary classes and\nfunctions).\n\nThis method is called whenever a class or a function object is\nneeded.  Both arguments passed are str objects.",
    ),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(unpickler_sizeof))
        .with_doc("__sizeof__($self, /)\n--\n\nReturns size in memory, in bytes."),
    MethodDef::getset("persistent_load", get_persistent_load, set_persistent_load),
    MethodDef::getset("memo", get_memo, set_memo),
];

static PROXY_METHODS: &[MethodDef] = &[
    MethodDef::method("clear", NativeFn::NoArgs(proxy_clear))
        .with_doc("clear($self, /)\n--\n\nRemove all items from memo."),
    MethodDef::method("copy", NativeFn::NoArgs(proxy_copy))
        .with_doc("copy($self, /)\n--\n\nCopy the memo to a new object."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(proxy_reduce))
        .with_doc("__reduce__($self, /)\n--\n\nImplement pickling support."),
    MethodDef::none("__hash__"),
];

/// Creates `_pickle.Unpickler` and `_pickle.UnpicklerMemoProxy`.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let proxy = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "UnpicklerMemoProxy",
            module: "_pickle",
            doc: None,
            layout: instance::layout(1),
            flags: TypeFlags::BASE_TYPE,
            methods: PROXY_METHODS,
        },
        &[],
    )?;
    vm.register_type(&UNPICKLER_MEMO_PROXY_TYPE, proxy);
    let unpickler = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "Unpickler",
            module: "_pickle",
            doc: Some(UNPICKLER_DOC),
            layout: native::layout(FIELDS),
            flags: TypeFlags::BASE_TYPE,
            methods: UNPICKLER_METHODS,
        },
        &[],
    )?;
    vm.register_type(&UNPICKLER_TYPE, unpickler);
    Ok(())
}

const UNPICKLER_DOC: &str = "Unpickler(file, *, fix_imports=True, encoding='ASCII', errors='strict', buffers=())\n--\n\nThis takes a binary file for reading a pickle data stream.\n\nThe protocol version of the pickle is detected automatically, so no\nprotocol argument is needed.  Bytes past the pickled object's\nrepresentation are ignored.\n\nThe argument *file* must have two methods, a read() method that takes\nan integer argument, and a readline() method that requires no\narguments.  Both methods should return bytes.  Thus *file* can be a\nbinary file object opened for reading, an io.BytesIO object, or any\nother custom object that meets this interface.\n\nOptional keyword arguments are *fix_imports*, *encoding* and *errors*,\nwhich are used to control compatibility support for pickle stream\ngenerated by Python 2.  If *fix_imports* is True, pickle will try to\nmap the old Python 2 names to the new names used in Python 3.  The\n*encoding* and *errors* tell pickle how to decode 8-bit string\ninstances pickled by Python 2; these default to 'ASCII' and 'strict',\nrespectively.  The *encoding* can be 'bytes' to read these 8-bit\nstring instances as bytes objects.";
