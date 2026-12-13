//! `node:fs`'s descriptor reads and writes and whole-file functions as natives: `readSync`,
//! `writeSync`, and `readFile`, `writeFile` and `appendFile` in their synchronous, callback
//! and promise forms (the promise forms also take a `FileHandle`).
//!
//! The common argument forms convert here, as Node v26's `lib/fs.js` and
//! `lib/internal/fs/promises.js` convert them; the others (an options object for the
//! offsets, other encodings of the text to write) go to `internal:fs/args`' `readArgs` and
//! `writeArgs`, ports of Node's code. A whole file is one `internal:fs` job: `readFile` /
//! `writeFile` of a path, `readFd` / `writeFd` of a descriptor. Reads and writes of a
//! descriptor run on the calling thread into and out of the caller's view, without a copy.
//! Writes to descriptors 1 and 2 first flush Python's `sys.stdout` / `sys.stderr`, which
//! buffer what `console.log` and `process.stdout.write` print, so the output keeps its order.
//!
//! What Node does with an `AbortSignal`, an async iterable of chunks, or `readFile`'s
//! `buffer` option runs in `internal:fs/contents`.

use abi::Value;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, attribute, call};

use super::super::{call_export, call_method, export_functions, get, is_nullish, node_error, number, str_is, throw, validate};
use super::forms::{callback_form, finish, promise_form, submit};
use super::sync::{args_helper, flag_bits, is_utf8, mode_of, small};
use super::{Shape, descriptor_arg, handle, path_named, uv_error};
use crate::js_runtime::buffers::{self, view_bytes};
use crate::js_runtime::fs_native::{self, NodeFinish};
use crate::js_runtime::ops_helpers::{is_primitive, js_truthy};
use crate::js_runtime::{arg, bigint, is_callable, name, vm_of};
use crate::state::VmThread;

/// The TS half: signals, iterables and `readFile`'s `buffer` option.
const CONTENTS: &str = "internal:fs/contents";

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("readSync", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: read_sync }).with_js_length(5),
    MethodDef::method("writeSync", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: write_sync }).with_js_length(5),
    MethodDef::method("readFileSync", NativeFn::Positional { min: 0, max: 2, f: read_file_sync }),
    MethodDef::method("writeFileSync", NativeFn::Positional { min: 0, max: 3, f: write_file_sync }),
    MethodDef::method("appendFileSync", NativeFn::Positional { min: 0, max: 3, f: append_file_sync }),
    MethodDef::method("readFile", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: read_file_callback }),
    MethodDef::method("writeFile", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: write_file_callback }),
    MethodDef::method("appendFile", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: append_file_callback }),
    MethodDef::method("readFilePromise", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: read_file_promise }),
    MethodDef::method("writeFilePromise", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: write_file_promise }),
    MethodDef::method("appendFilePromise", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: append_file_promise }),
];

/// Adds the functions to `internal:node/fs`.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    export_functions(&mut vm.rt, module, FUNCTIONS)
}

// ---------------------------------------------------------------------------------------
// Options.
// ---------------------------------------------------------------------------------------

/// A whole-file function's options, as Node's `getOptions` reads them: an encoding string, or
/// an object's `encoding`, `flag`, `mode`, `flush`, `signal` and (`readFile`) `buffer`.
pub(super) struct FileOptions {
    /// `undefined` when not given.
    pub(super) encoding: Value,
    pub(super) flag: Value,
    pub(super) mode: Value,
    pub(super) flush: bool,
    pub(super) signal: Value,
    pub(super) buffer: Value,
    /// The flag when `flag` is falsy.
    fallback: &'static str,
}

impl FileOptions {
    /// `readFile`'s options (`buffer` too).
    pub(super) fn read(rt: &mut Rt, options: Value, fallback: &'static str) -> PyResult<Self> {
        Self::parse(rt, options, fallback, false)
    }

    /// `writeFile`'s and `appendFile`'s options (`flush` validated, `mode` parsed).
    pub(super) fn write(rt: &mut Rt, options: Value, fallback: &'static str) -> PyResult<Self> {
        Self::parse(rt, options, fallback, true)
    }

    fn parse(rt: &mut Rt, options: Value, fallback: &'static str, write: bool) -> PyResult<Self> {
        let mut parsed = Self {
            encoding: Value::UNDEFINED,
            flag: Value::UNDEFINED,
            mode: Value::UNDEFINED,
            flush: false,
            signal: Value::UNDEFINED,
            buffer: Value::UNDEFINED,
            fallback,
        };
        if is_nullish(options) || is_callable(rt, options) {
            return Ok(parsed);
        }
        if Gc::<Str>::exact(options).is_some() {
            parsed.encoding = options;
            assert_encoding(rt, options)?;
            return Ok(parsed);
        }
        if is_primitive(options) {
            return Err(super::sync::invalid_options(rt, options));
        }
        let read = |rt: &mut Rt, key: &'static str| -> PyResult<Value> {
            let key = name(rt, key)?;
            get(rt, options, key)
        };
        parsed.encoding = read(rt, "encoding")?;
        if !str_is(parsed.encoding, "buffer") {
            assert_encoding(rt, parsed.encoding)?;
        }
        parsed.flag = read(rt, "flag")?;
        parsed.signal = read(rt, "signal")?;
        if write {
            let flush = read(rt, "flush")?;
            if !is_nullish(flush) {
                if !flush.is_bool() {
                    let label = name(rt, "options.flush")?;
                    validate(rt, "validateBoolean", &[flush, label])?;
                }
                parsed.flush = flush.as_bool();
            }
            let mode = read(rt, "mode")?;
            parsed.mode = if mode.is_undefined() { mode } else { mode_of(rt, mode)? };
        } else {
            parsed.buffer = read(rt, "buffer")?;
        }
        Ok(parsed)
    }

    /// Whether the natives run the call themselves: no signal to check between system calls,
    /// no caller's buffer to read into.
    pub(super) fn native(&self) -> bool {
        self.signal.is_undefined() && self.buffer.is_undefined()
    }

    /// `stringToFlags(options.flag || fallback)`.
    fn flags(&self, rt: &mut Rt) -> PyResult<Value> {
        let flag = if js_truthy(self.flag) { self.flag } else { name(rt, self.fallback)? };
        if let Some(bits) = flag_bits(flag) {
            return Ok(small(bits.into()));
        }
        if flag.is_int() && i32::try_from(flag.as_int()).is_ok() {
            return Ok(flag);
        }
        let fallback = name(rt, self.fallback)?;
        args_helper(rt, "flagsOf", &[flag, fallback])
    }

    /// `parseFileMode(options.mode, "mode", 0o666)`.
    fn file_mode(&self) -> Value {
        if self.mode.is_undefined() { small(0o666) } else { self.mode }
    }
}

/// Node's `assertEncoding`: a truthy encoding must be one `Buffer.isEncoding` knows.
fn assert_encoding(rt: &mut Rt, encoding: Value) -> PyResult<()> {
    if !js_truthy(encoding) || is_utf8(encoding) || str_is(encoding, "latin1") || str_is(encoding, "hex") || str_is(encoding, "base64") {
        return Ok(());
    }
    args_helper(rt, "assertEncoding", &[encoding]).map(drop)
}

/// The data a write sends, as the job takes it: a string to write as UTF-8, a view, or the
/// `Buffer` another encoding makes of a string; `None` for anything else.
pub(super) fn write_data(rt: &mut Rt, data: Value, encoding: Value) -> PyResult<Option<Value>> {
    if Gc::<Str>::exact(data).is_some() {
        if !js_truthy(encoding) || is_utf8(encoding) {
            return Ok(Some(data));
        }
        let class = buffer_class(rt)?;
        let from = name(rt, "from")?;
        return call_method(rt, class, from, &[data, encoding]).map(Some);
    }
    Ok(view_bytes(&data).is_some().then_some(data))
}

/// `Buffer`.
fn buffer_class(rt: &mut Rt) -> PyResult<Value> {
    super::super::export_of(vm_of(rt), "node:buffer", "Buffer")
}

/// `validateStringAfterArrayBufferView(data, "data")`'s error, thrown.
fn invalid_data(rt: &mut Rt, data: Value) -> objects::Raised {
    let made = (|| {
        let label = name(rt, "data")?;
        let kinds = ["string", "Buffer", "TypedArray", "DataView"];
        let mut names = Vec::with_capacity(kinds.len());
        for kind in kinds {
            names.push(name(rt, kind)?);
        }
        let expected = list::from_slice(rt, &names)?;
        node_error(rt, "invalidArgType", &[label, expected, data])
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// Whether `file` names a descriptor (Node's `isFd`: an int32).
fn is_fd(file: Value) -> bool {
    file.is_int() && i32::try_from(file.as_int()).is_ok()
}

// ---------------------------------------------------------------------------------------
// Offsets, lengths and positions.
// ---------------------------------------------------------------------------------------

/// Which function's argument forms a read or write converts.
#[derive(Clone, Copy)]
pub(super) enum ReadForm {
    /// `filehandle.read(buffer, offset, length, position)` / `(buffer, options)` / `(options)`.
    Handle,
    /// `fs.readSync(fd, buffer, offset, length, position)` / `(fd, buffer, options)`.
    Sync,
}

/// A read's converted arguments.
pub(super) struct ReadArgs {
    /// The view the bytes go to.
    pub(super) buffer: Value,
    pub(super) offset: usize,
    pub(super) length: usize,
    /// A number or BigInt; -1 reads from the current position.
    pub(super) position: Value,
}

impl ReadArgs {
    /// Converts `args` (after `fd` for `readSync`) as Node does, or throws Node's error.
    pub(super) fn convert(rt: &mut Rt, args: &[Value], form: ReadForm) -> PyResult<Self> {
        if let Some(fast) = Self::fast(args, form) {
            return Ok(fast);
        }
        let form_name = name(rt, if matches!(form, ReadForm::Handle) { "handle" } else { "sync" })?;
        let all = [form_name, small(args.len() as i64), arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3)];
        let converted = args_helper(rt, "readArgs", &all)?;
        let items = Gc::<List>::exact(converted).expect("readArgs returns an array");
        let item = |index| list::item_at(items, index).expect("four items");
        Ok(Self {
            buffer: item(0),
            offset: usize::try_from(item(1).as_int()).expect("a checked offset"),
            length: usize::try_from(item(2).as_int()).expect("a checked length"),
            position: item(3),
        })
    }

    /// The common forms: a view, and small integers or nothing for the rest.
    fn fast(args: &[Value], form: ReadForm) -> Option<Self> {
        let buffer = arg(args, 0);
        let (_, size) = view_bytes(&buffer)?;
        let options = arg(args, 1);
        let sync = matches!(form, ReadForm::Sync);
        // `readSync(fd, buffer[, options])`, and `null` options (`readSync`'s `typeof null`
        // is `"object"`): the whole buffer from the current position.
        let defaults = sync && (args.len() <= 2 || options.is_none());
        let (offset, length, position) = if defaults && is_nullish(options) {
            (0, size, -1)
        } else if !is_primitive(options) || defaults {
            return None;
        } else {
            let offset = match options {
                value if value.is_undefined() || (value.is_none() && !sync) => 0,
                value if value.is_int() && value.as_int() >= 0 => usize::try_from(value.as_int()).ok()?,
                _ => return None,
            };
            let length = arg(args, 2);
            let length = if is_nullish(length) {
                // `readSync`'s `length |= 0`; the promise form's `length ??= byteLength - offset`.
                if sync { 0 } else { size.checked_sub(offset)? }
            } else if length.is_int() && (0..=i64::from(i32::MAX)).contains(&length.as_int()) {
                length.as_int() as usize
            } else {
                return None;
            };
            let position = match arg(args, 3) {
                value if is_nullish(value) => -1,
                value if value.is_int() && value.as_int() >= -1 => value.as_int(),
                _ => return None,
            };
            (offset, length, position)
        };
        if length != 0 && (size == 0 || offset.checked_add(length)? > size) {
            return None;
        }
        Some(Self { buffer, offset, length, position: Value::int(position)? })
    }

    /// The position as the system call takes it.
    fn at(&self) -> i64 {
        if self.position.is_int() {
            return self.position.as_int();
        }
        if self.position.is_float() {
            return self.position.as_f64() as i64;
        }
        bigint::integer(self.position)
            .and_then(objects::int::operand_small)
            .and_then(|position| i64::try_from(position).ok())
            .unwrap_or(-1)
    }
}

/// Which function's argument forms a write converts.
#[derive(Clone, Copy)]
pub(super) enum WriteForm {
    /// `filehandle.write(...)`: an empty buffer writes nothing at once.
    Handle,
    /// `fs.writeSync(fd, ...)`.
    Sync,
}

/// A write's converted arguments.
pub(super) struct WriteArgs {
    /// A view, or (`text`) a string to write as UTF-8.
    pub(super) data: Value,
    pub(super) text: bool,
    pub(super) offset: usize,
    /// The bytes to write; for text, nonzero exactly when it is not empty.
    pub(super) length: usize,
    /// -1 writes at the current position.
    pub(super) position: i64,
}

impl WriteArgs {
    /// Converts `args` (after `fd` for `writeSync`) as Node does, or throws Node's error.
    pub(super) fn convert(rt: &mut Rt, args: &[Value], form: WriteForm) -> PyResult<Self> {
        if let Some(fast) = Self::fast(args, form) {
            return Ok(fast);
        }
        let form_name = name(rt, if matches!(form, WriteForm::Handle) { "handle" } else { "sync" })?;
        let all = [form_name, arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3)];
        let converted = args_helper(rt, "writeArgs", &all)?;
        let items = Gc::<List>::exact(converted).expect("writeArgs returns an array");
        let item = |index| list::item_at(items, index).expect("four items");
        Ok(Self {
            data: item(0),
            text: false,
            offset: usize::try_from(item(1).as_int()).expect("a checked offset"),
            length: usize::try_from(item(2).as_int()).expect("a checked length"),
            position: position_of(item(3)),
        })
    }

    fn fast(args: &[Value], form: WriteForm) -> Option<Self> {
        let data = arg(args, 0);
        if let Some(text) = Gc::<Str>::exact(data) {
            let encoding = arg(args, 2);
            if !encoding.is_undefined() && !is_utf8(encoding) {
                return None;
            }
            let length = usize::from(string::len(text) != 0);
            return Some(Self { data, text: true, offset: 0, length, position: position_of(arg(args, 1)) });
        }
        let (_, size) = view_bytes(&data)?;
        if size == 0 && matches!(form, WriteForm::Handle) {
            return Some(Self { data, text: false, offset: 0, length: 0, position: -1 });
        }
        let offset = arg(args, 1);
        if offset.is_none() {
            return Some(Self { data, text: false, offset: 0, length: size, position: -1 });
        }
        if !is_primitive(offset) {
            return None;
        }
        let offset = match offset {
            value if value.is_undefined() => 0,
            value if value.is_int() && (0..=size as i64).contains(&value.as_int()) => value.as_int() as usize,
            _ => return None,
        };
        let length = arg(args, 2);
        let length = if length.is_int() {
            usize::try_from(length.as_int()).ok().filter(|length| *length <= size - offset && *length <= i32::MAX as usize)?
        } else if length.is_float() {
            return None;
        } else {
            size - offset
        };
        Some(Self { data, text: false, offset, length, position: position_of(arg(args, 3)) })
    }
}

/// A write's position: a number as an integer (-1 below 0: the current position), anything
/// else the current position.
fn position_of(value: Value) -> i64 {
    if value.is_int() {
        return value.as_int().max(-1);
    }
    if value.is_float() && value.as_f64().is_finite() {
        return (value.as_f64().trunc() as i64).max(-1);
    }
    -1
}

/// A vectored read's or write's position (`readBuffers`/`writeBuffers`): a safe integer, else
/// the current position.
pub(super) fn safe_position(value: Value) -> i64 {
    if value.is_int() {
        return value.as_int().max(-1);
    }
    if value.is_float() {
        let position = value.as_f64();
        if position.fract() == 0.0 && position.abs() <= 9_007_199_254_740_991.0 {
            return (position as i64).max(-1);
        }
    }
    -1
}

/// `validateBufferArray(buffers)`: a list of the views (taken now, as the call sees them)
/// and their total length.
pub(super) fn buffer_array(rt: &mut Rt, buffers: Value) -> PyResult<(Value, usize)> {
    let Some(items) = Gc::<List>::downcast(buffers) else {
        return Err(invalid_buffers(rt, buffers));
    };
    let mut total = 0usize;
    let mut views = Vec::with_capacity(list::len(items));
    for index in 0..list::len(items) {
        let view = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
        let Some((_, size)) = view_bytes(&view) else {
            return Err(invalid_buffers(rt, buffers));
        };
        total += size;
        views.push(view);
    }
    if total > u32::MAX as usize {
        let label = name(rt, "length")?;
        validate(rt, "validateInteger", &[number(total as f64), label, small(0), number(f64::from(u32::MAX))])?;
    }
    Ok((list::from_slice(rt, &views)?, total))
}

/// `ERR_INVALID_ARG_TYPE("buffers", "ArrayBufferView[]", buffers)`, thrown.
fn invalid_buffers(rt: &mut Rt, buffers: Value) -> objects::Raised {
    let made = (|| {
        let label = name(rt, "buffers")?;
        let expected = name(rt, "ArrayBufferView[]")?;
        node_error(rt, "invalidArgType", &[label, expected, buffers])
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// `validateInteger(value, label)` of an integer argument (`undefined`: `fallback`).
pub(super) fn integer_arg(rt: &mut Rt, value: Value, label: &'static str, fallback: i64) -> PyResult<i64> {
    if value.is_undefined() {
        return Ok(fallback);
    }
    if value.is_int() {
        return Ok(value.as_int());
    }
    let shown = name(rt, label)?;
    validate(rt, "validateInteger", &[value, shown])?;
    Ok(value.as_f64() as i64)
}

// ---------------------------------------------------------------------------------------
// readSync and writeSync.
// ---------------------------------------------------------------------------------------

/// Flushes the Python stream that shares descriptor `fd` (`sys.stdout` for 1, `sys.stderr`
/// for 2): `console.log` and `process.stdout.write` buffer there, and a direct write must
/// not overtake them.
fn flush_stdio(rt: &mut Rt, fd: libc::c_int) -> PyResult<()> {
    let stream = match fd {
        1 => "stdout",
        2 => "stderr",
        _ => return Ok(()),
    };
    let sys = vm_of(rt).interpreter().sys_module();
    if sys.is_none() {
        return Ok(());
    }
    let key = name(rt, stream)?;
    let target = attribute::getattr(rt, sys, key)?;
    if target.is_none() {
        return Ok(());
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, target);
        let key = name(rt, "flush")?;
        let flush = attribute::getattr(rt, roots[0], key)?;
        call::call(rt, flush, &[], Value::NONE).map(drop)
    })
}

/// `fs.readSync(fd, buffer, offset, length, position)` or `(fd, buffer, options)`: one read
/// into `buffer`; the count.
fn read_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let rest = args.get(1..).unwrap_or_default();
    let read = ReadArgs::convert(rt, rest, ReadForm::Sync)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, read.buffer);
        roots.set(1, read.position);
        let fd = descriptor_arg(rt, arg(args, 0))?;
        if read.length == 0 {
            return Ok(small(0));
        }
        let at = read.at();
        let (offset, length) = (read.offset, read.length);
        let count = buffers::with_target(rt, roots[0], |target| match target.get_mut(offset..offset + length) {
            Some(span) => fs_native::read_now(fd, span, at),
            None => Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
        })?;
        match count {
            Ok(count) => Ok(number(count as f64)),
            Err(error) => Err(uv_error(rt, error, "read", Value::UNDEFINED, Value::UNDEFINED)),
        }
    })
}

/// `fs.writeSync(fd, buffer, offset, length, position)`, `(fd, buffer, options)` or
/// `(fd, string, position, encoding)`: one write; the count.
fn write_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let rest = args.get(1..).unwrap_or_default();
    let write = WriteArgs::convert(rt, rest, WriteForm::Sync)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, write.data);
        let fd = descriptor_arg(rt, arg(args, 0))?;
        flush_stdio(rt, fd)?;
        let count = if write.text {
            let text = Gc::<Str>::exact(roots[0]).expect("text");
            let bytes = buffers::utf8_of(rt, text)?;
            fs_native::write_now(fd, &bytes, write.position)
        } else {
            let (offset, length) = (write.offset, write.length);
            buffers::with_source(rt, roots[0], |_, bytes| {
                Ok(match bytes.get(offset..offset + length) {
                    Some(span) => fs_native::write_now(fd, span, write.position),
                    None => Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
                })
            })?
        };
        match count {
            Ok(count) => Ok(number(count as f64)),
            Err(error) => Err(uv_error(rt, error, "write", Value::UNDEFINED, Value::UNDEFINED)),
        }
    })
}

// ---------------------------------------------------------------------------------------
// Whole files.
// ---------------------------------------------------------------------------------------

/// The arguments of a whole-file job and how it finishes: `readFile`/`writeFile` of a path,
/// `readFd`/`writeFd` of a descriptor (a number, or a `FileHandle`'s owner).
struct Job {
    op: &'static str,
    args: [Value; 5],
    count: usize,
    finish: NodeFinish,
}

impl Job {
    /// Runs the job now.
    fn perform(self, rt: &mut Rt) -> PyResult<Value> {
        let Self { op, args, count, finish } = self;
        abi::rooted(rt, count + 1, |rt, roots| {
            roots.copy_from_slice(1, &args[..count]);
            let op = name(rt, op)?;
            roots.set(0, op);
            let all: Vec<Value> = (0..=count).map(|index| roots[index]).collect();
            fs_native::perform_node(rt, &all, &finish)
        })
    }

    /// Submits the job: a promise, or the callback called from a later tick.
    fn submit(self, rt: &mut Rt, callback: Value) -> PyResult<Value> {
        let Self { op, args, count, finish } = self;
        submit(rt, op, &args[..count], finish, callback)
    }
}

/// The job that reads all of `file` (a path, a descriptor, or a descriptor owner) as
/// `options` say. A failed read of a path names it in the callback and promise forms
/// (`asynchronous`), as Node's `ReadFileJob` does.
fn read_job(rt: &mut Rt, file: Value, options: &FileOptions, descriptor: bool, asynchronous: bool) -> PyResult<Job> {
    let shape = Shape::Contents(options.encoding);
    if descriptor {
        let finish = NodeFinish { syscall: "read", path: Value::UNDEFINED, dest: Value::UNDEFINED, shape, handle: Value::UNDEFINED };
        return Ok(Job { op: "readFd", args: [file, Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED], count: 1, finish });
    }
    let path = path_named(rt, file, "path")?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, path);
        let flags = options.flags(rt)?;
        let finish = NodeFinish { syscall: "open", path: roots[0], dest: Value::UNDEFINED, shape, handle: Value::UNDEFINED };
        Ok(Job { op: "readFile", args: [roots[0], flags, Value::from_bool(asynchronous), Value::UNDEFINED, Value::UNDEFINED], count: 3, finish })
    })
}

/// The job that writes `data` (as [`write_data`] made it) to `file` as `options` say.
fn write_job(rt: &mut Rt, file: Value, data: Value, options: &FileOptions, descriptor: bool) -> PyResult<Job> {
    if descriptor {
        let finish = finish("write", Value::UNDEFINED, Value::UNDEFINED, Shape::Unit);
        let flush = Value::from_bool(options.flush);
        return Ok(Job { op: "writeFd", args: [file, data, flush, Value::UNDEFINED, Value::UNDEFINED], count: 3, finish });
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(1, data);
        let path = path_named(rt, file, "path")?;
        roots.set(0, path);
        let flags = options.flags(rt)?;
        let mode = options.file_mode();
        let finish = finish("open", roots[0], Value::UNDEFINED, Shape::Unit);
        Ok(Job { op: "writeFile", args: [roots[0], flags, mode, roots[1], Value::from_bool(options.flush)], count: 5, finish })
    })
}

/// `fs.readFileSync(path | fd, options)`.
fn read_file_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (file, raw) = (arg(args, 0), arg(args, 1));
    let options = FileOptions::read(rt, raw, "r")?;
    if !options.buffer.is_undefined() {
        return call_export(rt, CONTENTS, "readFileSync", &[file, raw]);
    }
    read_job(rt, file, &options, is_fd(file), false)?.perform(rt)
}

/// `fs.writeFileSync(path | fd, data, options)`.
fn write_file_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    write_sync_with(rt, args, "w")
}

/// `fs.appendFileSync(path | fd, data, options)`.
fn append_file_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    write_sync_with(rt, args, "a")
}

fn write_sync_with(rt: &mut Rt, args: &[Value], fallback: &'static str) -> PyResult<Value> {
    let (file, data) = (arg(args, 0), arg(args, 1));
    let options = FileOptions::write(rt, arg(args, 2), fallback)?;
    let Some(data) = write_data(rt, data, options.encoding)? else {
        return Err(invalid_data(rt, data));
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, data);
        let descriptor = is_fd(file);
        if descriptor {
            flush_stdio(rt, file.as_int() as libc::c_int)?;
        }
        write_job(rt, file, roots[0], &options, descriptor)?.perform(rt).map(|_| Value::UNDEFINED)
    })
}

/// `fs.readFile(path | fd, options, callback)`.
fn read_file_callback(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    callback_form(rt, args, read_file_body)
}

fn read_file_body(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    let (file, raw) = (arg(args, 0), arg(args, 1));
    let options = FileOptions::read(rt, raw, "r")?;
    if !options.native() {
        return call_export(rt, CONTENTS, "readFile", &[file, raw, callback]);
    }
    read_job(rt, file, &options, is_fd(file), true)?.submit(rt, callback)
}

/// `fs.writeFile(path | fd, data, options, callback)`.
fn write_file_callback(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    callback_form(rt, args, write_file_body)
}

/// `fs.appendFile(path | fd, data, options, callback)`.
fn append_file_callback(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    callback_form(rt, args, append_file_body)
}

fn write_file_body(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    write_callback_with(rt, args, callback, "w")
}

fn append_file_body(rt: &mut Rt, args: &[Value], callback: Value) -> PyResult<Value> {
    write_callback_with(rt, args, callback, "a")
}

fn write_callback_with(rt: &mut Rt, args: &[Value], callback: Value, fallback: &'static str) -> PyResult<Value> {
    let (file, data, raw) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let options = FileOptions::write(rt, raw, fallback)?;
    let Some(data) = write_data(rt, data, options.encoding)? else {
        return Err(invalid_data(rt, data));
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, data);
        if !options.native() {
            let flag = name(rt, fallback)?;
            return call_export(rt, CONTENTS, "writeFile", &[file, roots[0], raw, callback, flag]);
        }
        let descriptor = is_fd(file);
        if descriptor {
            flush_stdio(rt, file.as_int() as libc::c_int)?;
        }
        write_job(rt, file, roots[0], &options, descriptor)?.submit(rt, callback)
    })
}

/// `fsPromises.readFile(path | filehandle, options)`.
fn read_file_promise(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    promise_form(rt, args, read_promise_body)
}

fn read_promise_body(rt: &mut Rt, args: &[Value], _: Value) -> PyResult<Value> {
    let (file, raw) = (arg(args, 0), arg(args, 1));
    let options = FileOptions::read(rt, raw, "r")?;
    if !options.native() {
        return call_export(rt, CONTENTS, "readFilePromise", &[file, raw]);
    }
    match handle::descriptor(rt, file)? {
        Some(descriptor) => {
            // Node reads `filehandle.fd`: a closed handle's -1 fails the binding's check.
            if descriptor.is_int() {
                descriptor_arg(rt, descriptor)?;
            }
            read_job(rt, descriptor, &options, true, true)?.submit(rt, Value::UNDEFINED)
        }
        None => read_job(rt, file, &options, false, true)?.submit(rt, Value::UNDEFINED),
    }
}

/// `fsPromises.writeFile(path | filehandle, data, options)`.
fn write_file_promise(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    promise_form(rt, args, write_promise_body)
}

/// `fsPromises.appendFile(path | filehandle, data, options)`.
fn append_file_promise(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    promise_form(rt, args, append_promise_body)
}

fn write_promise_body(rt: &mut Rt, args: &[Value], _: Value) -> PyResult<Value> {
    write_promise_with(rt, args, "w")
}

fn append_promise_body(rt: &mut Rt, args: &[Value], _: Value) -> PyResult<Value> {
    write_promise_with(rt, args, "a")
}

fn write_promise_with(rt: &mut Rt, args: &[Value], fallback: &'static str) -> PyResult<Value> {
    let (file, data, raw) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let options = FileOptions::write(rt, raw, fallback)?;
    let converted = if options.native() { write_data(rt, data, options.encoding)? } else { None };
    let Some(converted) = converted else {
        // Iterables, signals and the errors for other data: Node's code.
        let flag = name(rt, fallback)?;
        return call_export(rt, CONTENTS, "writeFilePromise", &[file, data, raw, flag]);
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, converted);
        match handle::descriptor(rt, file)? {
            Some(descriptor) => {
                if descriptor.is_int() {
                    descriptor_arg(rt, descriptor)?;
                }
                let unflushed = FileOptions { flush: false, ..options };
                write_job(rt, descriptor, roots[0], &unflushed, true)?.submit(rt, Value::UNDEFINED)
            }
            None => write_job(rt, file, roots[0], &options, false)?.submit(rt, Value::UNDEFINED),
        }
    })
}
