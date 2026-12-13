//! `fs/promises`' `FileHandle` as an open native class (ADR 0200), ported from Node v26's
//! `lib/internal/fs/promises.js`.
//!
//! A `FileHandle` is an `EventEmitter` with Node's own properties: `close` (a function bound
//! to the handle, as Node's arrow function is), `Symbol(kHandle)` (the descriptor's owner,
//! `fs_native::handle::Owner`, which prints as `FileHandle {}`), `Symbol(kFd)`,
//! `Symbol(kRefs)` and `Symbol(kClosePromise)`; a deferred close adds `Symbol(kCloseResolve)`
//! and `Symbol(kCloseReject)`, a transfer `Symbol(kCloseReason)`, a web stream
//! `Symbol(kLocked)`.
//!
//! Every operation runs as Node's `fsCall`: `EBADF` (`file closed`) once `kFd` is -1, else a
//! reference (`kRefs`) for as long as it runs. The common argument forms convert here and go
//! to the file system pool as one `internal:fs` job ([`fs_native::submit_node`]) that names the
//! handle, so its completion releases the reference before the promise settles. A `close`
//! while operations run waits for the last release; the last release closes the descriptor.
//! Argument forms the natives do not convert themselves (options objects, other encodings,
//! iterables, abort signals) and the stream glue run in `internal:fs/file-handle`, under the
//! same references.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeFn, PyResult, Raised, Rt, descr, native};

use super::super::events::{self, EventEmitter};
use super::super::{Key, add_number, call_export, call_method, emit_value, get, is_nullish, node_error, number, number_is, set, throw};
use super::io::{self, FileOptions};
use super::sync::{mode_of, owner_of, small, time_of};
use super::{Shape, io_result};
use crate::binding::{This, native};
use crate::js_runtime::fs_native::handle::Owner;
use crate::js_runtime::fs_native::{self, NodeFinish};
use crate::js_runtime::ops_helpers::js_truthy;
use crate::js_runtime::{JS_ERROR_TYPE, arg, construct, int_value, name, promise, type_rt, vm_of};
use crate::state::VmThread;

static HANDLE: Key = Key::symbol("kHandle");
static FD: Key = Key::symbol("kFd");
static REFS: Key = Key::symbol("kRefs");
static CLOSE_PROMISE: Key = Key::symbol("kClosePromise");
static CLOSE_RESOLVE: Key = Key::symbol("kCloseResolve");
static CLOSE_REJECT: Key = Key::symbol("kCloseReject");
static CLOSE_REASON: Key = Key::symbol("kCloseReason");
static LOCKED: Key = Key::symbol("kLocked");
static CLOSE: Key = Key::name("close");
static FINALLY: Key = Key::name("finally");
static THEN: Key = Key::name("then");
static CODE: Key = Key::name("code");
static SYSCALL: Key = Key::name("syscall");
static BIGINT: Key = Key::name("bigint");
static BUFFER: Key = Key::name("buffer");
static BUFFERS: Key = Key::name("buffers");
static BYTES_READ: Key = Key::name("bytesRead");
static BYTES_WRITTEN: Key = Key::name("bytesWritten");

/// The TS half: argument forms and stream glue (`internal:fs/file-handle`).
const GLUE: &str = "internal:fs/file-handle";

/// The `close` own property: `handle.close()` with the handle bound, as Node's arrow is.
static CLOSE_DEF: MethodDef = MethodDef::method("close", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: close_bound }).with_js_length(0);
/// Clears `kClosePromise` once an immediate close settles.
static CLOSED_DEF: MethodDef = MethodDef::method("", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: closed });
/// Clears `kClosePromise`, `kCloseReject` and `kCloseResolve` once a deferred close settles.
static DEFERRED_CLOSED_DEF: MethodDef = MethodDef::method("", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: deferred_closed });

/// Node's `FileHandle`.
pub(crate) struct FileHandle;

#[native(js, open, module = "fs", extends = EventEmitter, fields = [
    "_events", "_eventsCount", "_maxListeners", "close", "[shapeMode]", "[kCapture]", "[kHandle]", "[kFd]", "[kRefs]",
    "[kClosePromise]",
])]
impl FileHandle {
    /// `new FileHandle(filehandle)`: `filehandle` is the descriptor's owner, or nothing.
    #[constructor]
    fn new(this: This, rt: &mut Rt, filehandle: Value) -> PyResult<()> {
        let this = this.value();
        abi::rooted(rt, 3, |rt, roots| {
            roots.set(0, this);
            roots.set(1, filehandle);
            events::init(rt, roots[0], Value::UNDEFINED)?;
            let close = descr::new_native_function(rt, &CLOSE_DEF, roots[0])?;
            roots.set(2, close);
            let key = CLOSE.get(rt)?;
            set(rt, roots[0], key, roots[2])?;
            put(rt, roots[0], &HANDLE, roots[1])?;
            let fd = if let Some(owner) = native::get::<Owner>(&roots[1]) {
                int_value(i64::from(owner.fd()))
            } else if js_truthy(roots[1]) {
                let key = name(rt, "fd")?;
                get(rt, roots[1], key)?
            } else {
                int_value(-1)
            };
            put(rt, roots[0], &FD, fd)?;
            put(rt, roots[0], &REFS, small(1))?;
            put(rt, roots[0], &CLOSE_PROMISE, Value::NONE)
        })
    }

    /// The `async_hooks` id of the handle's resource.
    #[native(hidden)]
    fn get_async_id(this: This, rt: &mut Rt) -> PyResult<Value> {
        let owner = own(rt, this.value(), &HANDLE)?;
        match native::get::<Owner>(&owner) {
            Some(owner) => Ok(number(owner.async_id() as f64)),
            None => Err(crate::js_runtime::type_error(rt, "Cannot read properties of null (reading 'getAsyncId')")),
        }
    }

    /// The descriptor, -1 once closed.
    #[getter]
    fn fd(this: This, rt: &mut Rt) -> PyResult<Value> {
        own(rt, this.value(), &FD)
    }

    /// `filehandle.appendFile(data, options)`: `writeFile` with flag `a`.
    #[native(hidden)]
    fn append_file(this: This, rt: &mut Rt, data: Value, options: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "writeFile", &[data, options, Value::TRUE], write_file_op)
    }

    /// `filehandle.chmod(mode)`.
    #[native(hidden)]
    fn chmod(this: This, rt: &mut Rt, mode: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "fchmod", &[mode], |rt, this, owner, args| {
            let mode = mode_of(rt, args[0])?;
            submit(rt, this, "fchmod", &[owner, mode], "fchmod", Shape::Unit)
        })
    }

    /// `filehandle.chown(uid, gid)`.
    #[native(hidden)]
    fn chown(this: This, rt: &mut Rt, uid: Value, gid: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "fchown", &[uid, gid], |rt, this, owner, args| {
            let uid = owner_of(rt, args[0], "uid")?;
            let gid = owner_of(rt, args[1], "gid")?;
            submit(rt, this, "fchown", &[owner, uid, gid], "fchown", Shape::Unit)
        })
    }

    /// `filehandle.datasync()`.
    #[native(hidden)]
    fn datasync(this: This, rt: &mut Rt) -> PyResult<Value> {
        fs_call(rt, this.value(), "fdatasync", &[], |rt, this, owner, _| submit(rt, this, "fdatasync", &[owner], "fdatasync", Shape::Unit))
    }

    /// `filehandle.sync()`.
    #[native(hidden)]
    fn sync(this: This, rt: &mut Rt) -> PyResult<Value> {
        fs_call(rt, this.value(), "fsync", &[], |rt, this, owner, _| submit(rt, this, "fsync", &[owner], "fsync", Shape::Unit))
    }

    /// `filehandle.read(buffer, offset, length, position)`, `read(buffer, options)` or
    /// `read(options)`: `{ bytesRead, buffer }`.
    #[native(hidden)]
    fn read(this: This, rt: &mut Rt, buffer: Value, offset: Value, length: Value, position: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "read", &[buffer, offset, length, position], read_op)
    }

    /// `filehandle.readv(buffers, position)`: `{ bytesRead, buffers }`.
    #[native(hidden)]
    fn readv(this: This, rt: &mut Rt, buffers: Value, position: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "readv", &[buffers, position], |rt, this, owner, args| {
            let (views, total) = io::buffer_array(rt, args[0])?;
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, views);
                let position = io::safe_position(args[1]);
                if total == 0 {
                    return ready_count(rt, &BYTES_READ, &BUFFERS, args[0]);
                }
                let shape = Shape::ReadVector { buffers: args[0], views: roots[0] };
                submit(rt, this, "fdRead", &[owner, number(total as f64), number(position as f64)], "read", shape)
            })
        })
    }

    /// `filehandle.readFile(options)`: the contents from the current position.
    #[native(hidden)]
    fn read_file(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "readFile", &[options], |rt, this, owner, args| {
            let options = FileOptions::read(rt, args[0], "r")?;
            if !options.native() {
                return glue(rt, "readFile", &[this, args[0]]).map(Outcome::Glue);
            }
            submit(rt, this, "readFd", &[owner], "read", Shape::Contents(options.encoding))
        })
    }

    /// `filehandle.readLines(options)`: a `readline` interface over `createReadStream`.
    #[native(hidden)]
    fn read_lines(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        call_export(rt, GLUE, "readLines", &[this.value(), options])
    }

    /// `filehandle.stat(options)`.
    #[native(hidden)]
    fn stat(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "fstat", &[options], |rt, this, owner, args| {
            let bigint = if args[0].is_undefined() {
                false
            } else {
                let key = BIGINT.get(rt)?;
                get(rt, args[0], key)? == Value::TRUE
            };
            submit(rt, this, "stat", &[owner, Value::TRUE], "fstat", Shape::Stats { bigint, quiet: false })
        })
    }

    /// `filehandle.truncate(len = 0)`.
    #[native(hidden)]
    fn truncate(this: This, rt: &mut Rt, len: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "ftruncate", &[len], |rt, this, owner, args| {
            let len = io::integer_arg(rt, args[0], "len", 0)?;
            submit(rt, this, "ftruncate", &[owner, number(len.max(0) as f64)], "ftruncate", Shape::Unit)
        })
    }

    /// `filehandle.utimes(atime, mtime)`.
    #[native(hidden)]
    fn utimes(this: This, rt: &mut Rt, atime: Value, mtime: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "futimes", &[atime, mtime], |rt, this, owner, args| {
            let atime = time_of(rt, args[0], "atime")?;
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, atime);
                let mtime = time_of(rt, args[1], "mtime")?;
                submit(rt, this, "futimes", &[owner, roots[0], mtime], "futime", Shape::Unit)
            })
        })
    }

    /// `filehandle.write(buffer, offset, length, position)`, `write(buffer, options)` or
    /// `write(string, position, encoding)`: `{ bytesWritten, buffer }`.
    #[native(hidden)]
    fn write(this: This, rt: &mut Rt, buffer: Value, offset: Value, length: Value, position: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "write", &[buffer, offset, length, position], write_op)
    }

    /// `filehandle.writev(buffers, position)`: `{ bytesWritten, buffers }`.
    #[native(hidden)]
    fn writev(this: This, rt: &mut Rt, buffers: Value, position: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "writev", &[buffers, position], |rt, this, owner, args| {
            let (views, total) = io::buffer_array(rt, args[0])?;
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, views);
                let position = io::safe_position(args[1]);
                if list::len(Gc::<List>::exact(roots[0]).expect("views")) == 0 {
                    return ready_count(rt, &BYTES_WRITTEN, &BUFFERS, args[0]);
                }
                let total = number(total as f64);
                submit(rt, this, "fdWritev", &[owner, roots[0], number(position as f64), total], "write", Shape::WroteVector(args[0]))
            })
        })
    }

    /// `filehandle.writeFile(data, options)`: all of `data` from the current position.
    #[native(hidden)]
    fn write_file(this: This, rt: &mut Rt, data: Value, options: Value) -> PyResult<Value> {
        fs_call(rt, this.value(), "writeFile", &[data, options, Value::FALSE], write_file_op)
    }

    /// `filehandle.readableWebStream(options)`: a byte `ReadableStream` of the file.
    #[native(hidden)]
    fn readable_web_stream(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        call_export(rt, GLUE, "readableWebStream", &[this.value(), options])
    }

    /// `filehandle.createReadStream(options)`: `new ReadStream(undefined, { ...options, fd })`.
    #[native(hidden)]
    fn create_read_stream(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        call_export(rt, GLUE, "createReadStream", &[this.value(), options])
    }

    /// `filehandle.createWriteStream(options)`: `new WriteStream(undefined, { ...options, fd })`.
    #[native(hidden)]
    fn create_write_stream(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        call_export(rt, GLUE, "createWriteStream", &[this.value(), options])
    }

    /// `await this.close()`.
    #[native(hidden, js = "[Symbol.asyncDispose]")]
    fn async_dispose(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        abi::rooted(rt, 2, |rt, roots| {
            let result = promise::new_promise(vm_of(rt))?;
            roots.set(0, result);
            let key = CLOSE.get(rt)?;
            match call_method(rt, this, key, &[]) {
                Ok(closing) => {
                    roots.set(1, closing);
                    promise::resolve(vm_of(rt), roots[0], roots[1])?;
                }
                Err(_) => {
                    let reason = super::super::caught(rt)?;
                    promise::reject(vm_of(rt), roots[0], reason)?;
                }
            }
            Ok(roots[0])
        })
    }

    /// `filehandle.pull(...transforms, options)`: the file as an async iterable of chunk
    /// batches (Node's `--experimental-stream-iter` API).
    #[native(hidden)]
    fn pull(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        iteration(rt, this.value(), args, false)
    }

    /// `filehandle.pullSync(...transforms, options)`: as `pull`, synchronously.
    #[native(hidden)]
    fn pull_sync(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        iteration(rt, this.value(), args, true)
    }

    /// `filehandle.writer(options)`: a batch writer at the current or a given position.
    #[native(hidden)]
    fn writer(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        call_export(rt, GLUE, "writer", &[this.value(), options])
    }
}

/// `pull`/`pullSync` through the TS glue, its arguments as an array.
fn iteration(rt: &mut Rt, this: Value, args: &[Value], sync: bool) -> PyResult<Value> {
    let rest = list::from_slice(rt, args)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, rest);
        call_export(rt, GLUE, "pull", &[this, roots[0], Value::from_bool(sync)])
    })
}

/// What a `FileHandle` operation does once `fsCall`'s checks pass: a job whose completion
/// releases the handle, a promise of the TS glue (which holds a reference of its own), or a
/// value; the reference is released at once for the last two.
pub(super) enum Outcome {
    Pending(Value),
    Glue(Value),
    Ready(Value),
}

/// An operation: the handle, its descriptor's owner and the method's arguments.
type Operation = fn(&mut Rt, Value, Value, &[Value]) -> PyResult<Outcome>;

/// Node's `fsCall(fn, handle, ...args)`: a promise, rejected with `EBADF` once the handle is
/// closed or with what the operation throws; the handle is referenced while it runs.
fn fs_call(rt: &mut Rt, this: Value, syscall: &'static str, args: &[Value], operation: Operation) -> PyResult<Value> {
    abi::rooted(rt, args.len() + 2, |rt, roots| {
        roots.set(0, this);
        roots.copy_from_slice(2, args);
        let held: Vec<Value> = (2..args.len() + 2).map(|index| roots[index]).collect();
        let label = name(rt, syscall)?;
        let outcome = match acquire(rt, roots[0], label) {
            Err(_) => Err(super::super::caught(rt)?),
            Ok(owner) => {
                roots.set(1, owner);
                match operation(rt, roots[0], roots[1], &held) {
                    Ok(Outcome::Pending(pending)) => return Ok(pending),
                    Ok(Outcome::Glue(pending)) => {
                        roots.set(1, pending);
                        unref(rt, roots[0])?;
                        return Ok(roots[1]);
                    }
                    Ok(Outcome::Ready(value)) => {
                        roots.set(1, value);
                        unref(rt, roots[0])?;
                        Ok(roots[1])
                    }
                    Err(_) => {
                        let reason = super::super::caught(rt)?;
                        roots.set(1, reason);
                        unref(rt, roots[0])?;
                        Err(roots[1])
                    }
                }
            }
        };
        let settled = promise::new_promise(vm_of(rt))?;
        roots.set(0, settled);
        match outcome {
            Ok(value) => promise::fulfill(vm_of(rt), roots[0], value)?,
            Err(reason) => promise::reject(vm_of(rt), roots[0], reason)?,
        }
        Ok(roots[0])
    })
}

/// `fsCall`'s checks and `handle[kRef]()`: the descriptor's owner (`kHandle`).
fn acquire(rt: &mut Rt, this: Value, syscall: Value) -> PyResult<Value> {
    let refs = own(rt, this, &REFS)?;
    if refs.is_undefined() {
        let message = crate::js_runtime::new_str(rt, "handle must be an instance of FileHandle")?;
        let code = name(rt, "ERR_INTERNAL_ASSERTION")?;
        let error = node_error(rt, "codedError", &[code, message])?;
        return Err(throw(rt, error));
    }
    let fd = own(rt, this, &FD)?;
    if number_is(fd, -1) {
        return Err(closed_error(rt, this, syscall));
    }
    let refs = add_number(rt, refs, 1)?;
    put(rt, this, &REFS, refs)?;
    own(rt, this, &HANDLE)
}

/// `fsCall`'s error for a closed handle: `Error(kCloseReason ?? "file closed")` with `code`
/// `EBADF` and the operation as `syscall`.
fn closed_error(rt: &mut Rt, this: Value, syscall: Value) -> Raised {
    let made = abi::rooted(rt, 1, |rt, kept| {
        kept.set(0, syscall);
        let reason = own(rt, this, &CLOSE_REASON)?;
        let message = if is_nullish(reason) { crate::js_runtime::new_str(rt, "file closed")? } else { reason };
        let class = type_rt(rt, &JS_ERROR_TYPE).expect("Error is installed").value(rt);
        let error = construct(rt, class, &[message])?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, error);
            let code = name(rt, "EBADF")?;
            let key = CODE.get(rt)?;
            set(rt, roots[0], key, code)?;
            let key = SYSCALL.get(rt)?;
            set(rt, roots[0], key, kept[0])?;
            Ok(roots[0])
        })
    });
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// Submits the `internal:fs` operation `op` (its target is the handle's owner) for the
/// handle: its completion releases the reference.
fn submit(rt: &mut Rt, this: Value, op: &'static str, args: &[Value], syscall: &'static str, shape: Shape) -> PyResult<Outcome> {
    abi::rooted(rt, args.len() + 1, |rt, roots| {
        roots.copy_from_slice(1, args);
        let op = name(rt, op)?;
        roots.set(0, op);
        let all: Vec<Value> = (0..=args.len()).map(|index| roots[index]).collect();
        let finish = NodeFinish { syscall, path: Value::UNDEFINED, dest: Value::UNDEFINED, shape, handle: this };
        fs_native::submit_node(rt, &all, finish, Value::UNDEFINED).map(Outcome::Pending)
    })
}

/// An empty read or write's result: `{ <counted>: 0, <key>: value }`.
fn ready_count(rt: &mut Rt, counted: &'static Key, key: &'static Key, value: Value) -> PyResult<Outcome> {
    io_result(rt, counted, small(0), key, value).map(Outcome::Ready)
}

/// Runs the TS glue's `name(...args)`: its promise.
fn glue(rt: &mut Rt, function: &'static str, args: &[Value]) -> PyResult<Value> {
    call_export(rt, GLUE, function, args)
}

/// `read`'s operation: Node's argument forms, then one read into the buffer.
fn read_op(rt: &mut Rt, this: Value, owner: Value, args: &[Value]) -> PyResult<Outcome> {
    let read = io::ReadArgs::convert(rt, args, io::ReadForm::Handle)?;
    if read.length == 0 {
        return ready_count(rt, &BYTES_READ, &BUFFER, read.buffer);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, read.buffer);
        roots.set(1, read.position);
        let shape = Shape::ReadInto { buffer: roots[0], offset: read.offset };
        submit(rt, this, "fdRead", &[owner, number(read.length as f64), roots[1]], "read", shape)
    })
}

/// `write`'s operation: Node's argument forms, then one write of the bytes.
fn write_op(rt: &mut Rt, this: Value, owner: Value, args: &[Value]) -> PyResult<Outcome> {
    let original = args[0];
    let write = io::WriteArgs::convert(rt, args, io::WriteForm::Handle)?;
    if write.length == 0 {
        return ready_count(rt, &BYTES_WRITTEN, &BUFFER, original);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, write.data);
        let range = [number(write.offset as f64), number(write.length as f64)];
        submit(rt, this, "fdWrite", &[owner, roots[0], number(write.position as f64), range[0], range[1]], "write", Shape::Wrote(original))
    })
}

/// `writeFile`/`appendFile`'s operation (the third argument says which): all of the data,
/// written from the current position; iterables, other encodings and signals in the glue.
fn write_file_op(rt: &mut Rt, this: Value, owner: Value, args: &[Value]) -> PyResult<Outcome> {
    let fallback = if args[2] == Value::TRUE { "a" } else { "w" };
    let options = FileOptions::write(rt, args[1], fallback)?;
    let data = if options.native() { io::write_data(rt, args[0], options.encoding)? } else { None };
    let Some(data) = data else {
        return glue(rt, "writeFile", &[this, args[0], args[1], args[2]]).map(Outcome::Glue);
    };
    submit(rt, this, "writeFd", &[owner, data, Value::FALSE], "write", Shape::Unit)
}

/// `handle[kUnref]()`: releases one reference; the last one closes the descriptor and
/// settles the deferred close with the outcome.
///
/// # Errors
/// Submitting the close.
pub(super) fn unref(rt: &mut Rt, this: Value) -> PyResult<()> {
    let refs = own(rt, this, &REFS)?;
    let refs = add_number(rt, refs, -1)?;
    put(rt, this, &REFS, refs)?;
    if !number_is(refs, 0) {
        return Ok(());
    }
    put(rt, this, &FD, int_value(-1))?;
    let closing = close_owner(rt, this)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, closing);
        let resolve = own(rt, this, &CLOSE_RESOLVE)?;
        roots.set(1, resolve);
        let reject = own(rt, this, &CLOSE_REJECT)?;
        roots.set(2, reject);
        let then = THEN.get(rt)?;
        call_method(rt, roots[0], then, &[roots[1], roots[2]]).map(drop)
    })
}

/// `this[kHandle].close()`: a promise of the descriptor's close.
fn close_owner(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let owner = own(rt, this, &HANDLE)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, owner);
        let op = name(rt, "close")?;
        roots.set(1, op);
        let finish = NodeFinish { syscall: "close", path: Value::UNDEFINED, dest: Value::UNDEFINED, shape: Shape::Unit, handle: Value::UNDEFINED };
        fs_native::submit_node(rt, &[roots[1], roots[0]], finish, Value::UNDEFINED)
    })
}

/// The bound `close`: Node's `FileHandle.close` arrow function.
fn close_bound(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    abi::rooted(rt, 4, |rt, roots| {
        roots.set(0, this);
        let fd = own(rt, roots[0], &FD)?;
        if number_is(fd, -1) {
            return promise::resolved(vm_of(rt), Value::UNDEFINED);
        }
        let pending = own(rt, roots[0], &CLOSE_PROMISE)?;
        if js_truthy(pending) {
            return Ok(pending);
        }
        let refs = own(rt, roots[0], &REFS)?;
        let refs = add_number(rt, refs, -1)?;
        put(rt, roots[0], &REFS, refs)?;
        let (settling, cleanup) = if number_is(refs, 0) {
            put(rt, roots[0], &FD, int_value(-1))?;
            (close_owner(rt, roots[0])?, &CLOSED_DEF)
        } else {
            let deferred = promise::new_promise(vm_of(rt))?;
            roots.set(1, deferred);
            let (resolve, reject, _) = promise::resolving_functions(vm_of(rt), roots[1])?;
            roots.set(2, resolve);
            roots.set(3, reject);
            put(rt, roots[0], &CLOSE_RESOLVE, roots[2])?;
            put(rt, roots[0], &CLOSE_REJECT, roots[3])?;
            (roots[1], &DEFERRED_CLOSED_DEF)
        };
        roots.set(1, settling);
        let cleanup = descr::new_native_function(rt, cleanup, roots[0])?;
        roots.set(2, cleanup);
        let key = FINALLY.get(rt)?;
        let closing = call_method(rt, roots[1], key, &[roots[2]])?;
        roots.set(1, closing);
        put(rt, roots[0], &CLOSE_PROMISE, roots[1])?;
        let event = CLOSE.get(rt)?;
        emit_value(rt, roots[0], event, &[])?;
        Ok(roots[1])
    })
}

/// `() => { this[kClosePromise] = undefined; }`.
fn closed(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    put(rt, this, &CLOSE_PROMISE, Value::UNDEFINED)?;
    Ok(Value::UNDEFINED)
}

/// `() => { this[kClosePromise] = this[kCloseReject] = this[kCloseResolve] = undefined; }`.
fn deferred_closed(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    put(rt, this, &CLOSE_PROMISE, Value::UNDEFINED)?;
    put(rt, this, &CLOSE_REJECT, Value::UNDEFINED)?;
    put(rt, this, &CLOSE_RESOLVE, Value::UNDEFINED)?;
    Ok(Value::UNDEFINED)
}

/// `this[key]`.
fn own(rt: &mut Rt, this: Value, key: &'static Key) -> PyResult<Value> {
    let key = key.get(rt)?;
    get(rt, this, key)
}

/// `this[key] = value`.
fn put(rt: &mut Rt, this: Value, key: &'static Key, value: Value) -> PyResult<()> {
    let key = key.get(rt)?;
    set(rt, this, key, value)
}

/// Whether `value` is a `FileHandle` (Node's private brand: here `kRefs`, a key only this
/// module holds).
fn is_handle(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if !value.is_heap() || value.is_str() || crate::js_runtime::proxy::is_proxy(rt, value) {
        return Ok(false);
    }
    let key = REFS.get(rt)?;
    crate::js_runtime::protos::has_own(rt, value, key)
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("borrowFileHandle", NativeFn::Positional { min: 2, max: 2, f: borrow_handle }),
    MethodDef::method("refFileHandle", NativeFn::Positional { min: 1, max: 1, f: ref_handle }),
    MethodDef::method("unrefFileHandle", NativeFn::Positional { min: 1, max: 1, f: unref_handle }),
    MethodDef::method("lockFileHandle", NativeFn::Positional { min: 1, max: 2, f: lock_handle }),
    MethodDef::method("unlockFileHandle", NativeFn::Positional { min: 1, max: 1, f: unlock_handle }),
    MethodDef::method("closeFileHandleSync", NativeFn::Positional { min: 1, max: 1, f: close_handle_sync }),
    MethodDef::method("isFileHandle", NativeFn::Positional { min: 1, max: 1, f: is_file_handle }),
];

/// Adds the glue's natives to `internal:node/fs`.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    super::super::export_functions(&mut vm.rt, module, FUNCTIONS)
}

/// `borrowFileHandle(handle, syscall)`: `fsCall`'s checks and reference; the descriptor's
/// owner, for jobs the glue submits. `unrefFileHandle` releases it.
fn borrow_handle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    acquire(rt, args[0], args[1])
}

/// `refFileHandle(handle)`: `handle[kRef]()` (a stream's hold); the descriptor.
fn ref_handle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let refs = own(rt, args[0], &REFS)?;
    let refs = add_number(rt, refs, 1)?;
    put(rt, args[0], &REFS, refs)?;
    own(rt, args[0], &FD)
}

/// `unrefFileHandle(handle)`: `handle[kUnref]()`.
fn unref_handle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    unref(rt, args[0]).map(|()| Value::UNDEFINED)
}

/// `lockFileHandle(handle, fd)`: Node's `readableWebStream`/`lockForIteration` checks
/// (closed, closing, locked: `ERR_INVALID_STATE`), then `kLocked`. With `fd`, the handle must
/// still hold that descriptor.
fn lock_handle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    let fd = own(rt, this, &FD)?;
    let expected = arg(args, 1);
    let state = if number_is(fd, -1) || (!expected.is_undefined() && fd != expected) {
        Some("The FileHandle is closed")
    } else if js_truthy(own(rt, this, &CLOSE_PROMISE)?) {
        Some("The FileHandle is closing")
    } else if js_truthy(own(rt, this, &LOCKED)?) {
        Some("The FileHandle is locked")
    } else {
        None
    };
    if let Some(state) = state {
        return Err(invalid_state(rt, state));
    }
    put(rt, this, &LOCKED, Value::TRUE)?;
    Ok(fd)
}

/// `unlockFileHandle(handle)`: `handle[kLocked] = false`.
fn unlock_handle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    put(rt, args[0], &LOCKED, Value::FALSE).map(|()| Value::UNDEFINED)
}

/// `ERR_INVALID_STATE`: `Invalid state: <state>`.
fn invalid_state(rt: &mut Rt, state: &str) -> Raised {
    let made = (|| {
        let code = name(rt, "ERR_INVALID_STATE")?;
        let message = crate::js_runtime::new_str(rt, &format!("Invalid state: {state}"))?;
        node_error(rt, "codedError", &[code, message])
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// `closeFileHandleSync(handle)`: Node's `handle[kCloseSync]()`.
fn close_handle_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    let fd = own(rt, this, &FD)?;
    if number_is(fd, -1) {
        return Ok(Value::UNDEFINED);
    }
    if js_truthy(own(rt, this, &CLOSE_PROMISE)?) {
        return Err(invalid_state(rt, "The FileHandle is closing"));
    }
    put(rt, this, &FD, int_value(-1))?;
    let owner = own(rt, this, &HANDLE)?;
    if let Some(owner) = native::get::<Owner>(&owner)
        && let Err(error) = owner.close_now(rt)?
    {
        return Err(super::uv_error(rt, error, "close", Value::UNDEFINED, Value::UNDEFINED));
    }
    let event = CLOSE.get(rt)?;
    emit_value(rt, this, event, &[])?;
    Ok(Value::UNDEFINED)
}

/// `isFileHandle(value)`.
fn is_file_handle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    is_handle(rt, args[0]).map(Value::from_bool)
}

/// What `fsPromises.readFile`/`writeFile` of a `FileHandle` operate on (Node passes
/// `filehandle.fd`, outside `fsCall`): the descriptor's owner while it is open, else -1;
/// `None` when `value` is no `FileHandle`.
///
/// # Errors
/// What reading the handle's properties throws.
pub(super) fn descriptor(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    if !is_handle(rt, value)? {
        return Ok(None);
    }
    let fd = own(rt, value, &FD)?;
    if number_is(fd, -1) {
        return Ok(Some(int_value(-1)));
    }
    let owner = own(rt, value, &HANDLE)?;
    Ok(Some(if native::get::<Owner>(&owner).is_some() { owner } else { fd }))
}

/// The descriptor owner a transfer of `value` moves: `undefined` when `value` is no
/// `FileHandle`, `false` when (`validate`) it is closing or in use (Node's `kTransfer`
/// refuses `kClosePromise` and `kRefs > 1`), else the owner.
///
/// # Errors
/// What reading the handle's properties throws.
pub(in crate::js_runtime) fn transfer_owner(rt: &mut Rt, value: Value, validate: bool) -> PyResult<Value> {
    if !is_handle(rt, value)? {
        return Ok(Value::UNDEFINED);
    }
    if validate {
        let busy = js_truthy(own(rt, value, &CLOSE_PROMISE)?)
            || !number_is(own(rt, value, &REFS)?, 1)
            || js_truthy(own(rt, value, &LOCKED)?);
        if busy {
            return Ok(Value::FALSE);
        }
    }
    own(rt, value, &HANDLE)
}

/// Marks a transferred `FileHandle` as Node's `kTransfer` leaves it: no descriptor, no
/// owner, no references, and `EBADF` saying why.
///
/// # Errors
/// What setting the handle's properties throws.
pub(in crate::js_runtime) fn transferred(rt: &mut Rt, value: Value) -> PyResult<()> {
    put(rt, value, &FD, int_value(-1))?;
    let reason = crate::js_runtime::new_str(rt, "The FileHandle has been transferred")?;
    put(rt, value, &CLOSE_REASON, reason)?;
    put(rt, value, &HANDLE, Value::NONE)?;
    put(rt, value, &REFS, small(0))
}

/// A `FileHandle` over a received descriptor owner (Node's `kDeserialize`).
///
/// # Errors
/// Installing the class; what its constructor throws.
pub(in crate::js_runtime) fn from_owner(rt: &mut Rt, owner: Value) -> PyResult<Value> {
    let class = FileHandle::JS.install(vm_of(rt))?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, owner);
        construct(rt, class, &[roots[0]])
    })
}
