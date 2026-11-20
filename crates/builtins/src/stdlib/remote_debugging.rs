//! Native `_remote_debugging` and `sys.remote_exec` over x2's cooperative channel (ADR 0122).
//!
//! The client half lives here: `RemoteUnwinder` connects to the target's socket
//! ([`channel`]), sends requests and rebuilds CPython's result struct sequences from the
//! replies; `sys.remote_exec` sends one exec request. The target half is the [`listener`]
//! (started by the command line) and its asyncio walk ([`tasks`]).

mod binary;
mod channel;
mod docs;
mod listener;
mod tasks;

use core::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::unix::net::UnixStream;

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, attribute, bytes, call,
    dict, int, intern, list, native, object_of, string,
};
use vm::remote::{self, Reader, StackOptions};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};

pub use listener::{after_fork_child, start as start_listener, stop as stop_listener};

/// Registry identity of `_remote_debugging.RemoteUnwinder`.
pub static UNWINDER_TYPE: TypeKey = TypeKey::new("_remote_debugging.RemoteUnwinder");
/// Registry identity of `_remote_debugging.FrameInfo`.
pub static FRAME_INFO: TypeKey = TypeKey::new("_remote_debugging.FrameInfo");
/// Registry identity of `_remote_debugging.LocationInfo`.
pub static LOCATION_INFO: TypeKey = TypeKey::new("_remote_debugging.LocationInfo");
/// Registry identity of `_remote_debugging.ThreadInfo`.
pub static THREAD_INFO: TypeKey = TypeKey::new("_remote_debugging.ThreadInfo");
/// Registry identity of `_remote_debugging.InterpreterInfo`.
pub static INTERPRETER_INFO: TypeKey = TypeKey::new("_remote_debugging.InterpreterInfo");
/// Registry identity of `_remote_debugging.TaskInfo`.
pub static TASK_INFO: TypeKey = TypeKey::new("_remote_debugging.TaskInfo");
/// Registry identity of `_remote_debugging.CoroInfo`.
pub static CORO_INFO: TypeKey = TypeKey::new("_remote_debugging.CoroInfo");
/// Registry identity of `_remote_debugging.AwaitedInfo`.
pub static AWAITED_INFO: TypeKey = TypeKey::new("_remote_debugging.AwaitedInfo");
/// Registry identity of `_remote_debugging.GCStatsInfo`.
pub static GC_STATS_INFO: TypeKey = TypeKey::new("_remote_debugging.GCStatsInfo");
/// Registry identity of `_remote_debugging.GCMonitor`.
pub static GC_MONITOR_TYPE: TypeKey = TypeKey::new("_remote_debugging.GCMonitor");

/// CPython's `debugger_script_path_size`: paths of this many bytes or more are refused.
const SCRIPT_PATH_SIZE: usize = 512;

/// The struct sequences: key, name, documentation, fields.
static STRUCTS: &[(&TypeKey, &str, &str, &[StructSeqField])] = &[
    (
        &FRAME_INFO,
        "FrameInfo",
        "Information about a frame",
        &[
            StructSeqField::named("filename", Some("Source code filename")),
            StructSeqField::named(
                "location",
                Some("LocationInfo structseq or None when unavailable"),
            ),
            StructSeqField::named("funcname", Some("Function name")),
            StructSeqField::named(
                "opcode",
                Some("Opcode being executed (None if not gathered)"),
            ),
        ],
    ),
    (
        &LOCATION_INFO,
        "LocationInfo",
        "Source location information: (lineno, end_lineno, col_offset, end_col_offset)",
        &[
            StructSeqField::named("lineno", Some("Line number")),
            StructSeqField::named("end_lineno", Some("End line number")),
            StructSeqField::named("col_offset", Some("Column offset")),
            StructSeqField::named("end_col_offset", Some("End column offset")),
        ],
    ),
    (
        &THREAD_INFO,
        "ThreadInfo",
        "Information about a thread",
        &[
            StructSeqField::named("thread_id", Some("Thread ID")),
            StructSeqField::named(
                "status",
                Some("Thread status (flags: HAS_GIL, ON_CPU, UNKNOWN or legacy enum)"),
            ),
            StructSeqField::named("frame_info", Some("Frame information")),
        ],
    ),
    (
        &INTERPRETER_INFO,
        "InterpreterInfo",
        "Information about an interpreter",
        &[
            StructSeqField::named("interpreter_id", Some("Interpreter ID")),
            StructSeqField::named("threads", Some("List of threads in this interpreter")),
        ],
    ),
    (
        &TASK_INFO,
        "TaskInfo",
        "Information about an asyncio task",
        &[
            StructSeqField::named("task_id", Some("Task ID (memory address)")),
            StructSeqField::named("task_name", Some("Task name")),
            StructSeqField::named("coroutine_stack", Some("Coroutine call stack")),
            StructSeqField::named("awaited_by", Some("Tasks awaiting this task")),
        ],
    ),
    (
        &CORO_INFO,
        "CoroInfo",
        "Information about a coroutine",
        &[
            StructSeqField::named("call_stack", Some("Coroutine call stack")),
            StructSeqField::named("task_name", Some("Task name")),
        ],
    ),
    (
        &AWAITED_INFO,
        "AwaitedInfo",
        "Information about what a thread is awaiting",
        &[
            StructSeqField::named("thread_id", Some("Thread ID")),
            StructSeqField::named("awaited_by", Some("List of tasks awaited by this thread")),
        ],
    ),
    (
        &GC_STATS_INFO,
        "GCStatsInfo",
        "Information about a garbage collector stats sample",
        &[
            StructSeqField::named("gen", Some("GC generation number")),
            StructSeqField::named("iid", Some("Interpreter ID")),
            StructSeqField::named("ts_start", Some("Raw timestamp at collection start")),
            StructSeqField::named("ts_stop", Some("Raw timestamp at collection stop")),
            StructSeqField::named("collections", Some("Total number of collections")),
            StructSeqField::named("collected", Some("Total number of collected objects")),
            StructSeqField::named(
                "uncollectable",
                Some("Total number of uncollectable objects"),
            ),
            StructSeqField::named("candidates", Some("Total objects considered and traversed")),
            StructSeqField::named("heap_size", Some("Number of live objects")),
            StructSeqField::named("duration", Some("Total collection time, in seconds")),
        ],
    ),
];

/// The module's integer constants. `PROCESS_VM_READV_SUPPORTED` is CPython's value on the
/// platform (1 on Linux): it tells callers that remote inspection works there.
static CONSTANTS: &[(&str, u32)] = &[
    (
        "PROCESS_VM_READV_SUPPORTED",
        cfg!(target_os = "linux") as u32,
    ),
    ("THREAD_STATUS_GIL_REQUESTED", remote::STATUS_GIL_REQUESTED),
    ("THREAD_STATUS_HAS_EXCEPTION", remote::STATUS_HAS_EXCEPTION),
    ("THREAD_STATUS_HAS_GIL", remote::STATUS_HAS_GIL),
    ("THREAD_STATUS_MAIN_THREAD", remote::STATUS_MAIN_THREAD),
    ("THREAD_STATUS_ON_CPU", remote::STATUS_ON_CPU),
    ("THREAD_STATUS_UNKNOWN", remote::STATUS_UNKNOWN),
];

// ---------------------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------------------

/// The target's hello: its pid matches and whether it accepts scripts.
fn open(pid: u32) -> io::Result<(UnixStream, bool)> {
    let mut stream = channel::connect(pid)?;
    let hello = channel::receive(&mut stream)?;
    let mut input = Reader::new(&hello);
    let magic = input.bytes(channel::MAGIC.len());
    let version = input.u32();
    let target = input.u32();
    let enabled = input.u8();
    if magic != Some(&channel::MAGIC[..])
        || version != Some(channel::VERSION)
        || target != Some(pid)
    {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok((stream, enabled == Some(1)))
}

/// The error for a process x2 cannot attach to.
fn attach_error(rt: &mut Rt, pid: i32, error: &io::Error) -> Raised {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return super::posix::fd::raise_errno(rt, libc::EACCES, Value::NONE);
    }
    let cpython = u32::try_from(pid)
        .ok()
        .and_then(channel::executable_name)
        .is_some_and(|name| name.starts_with("python"));
    if cpython {
        return rt.raise(
            Exc::RuntimeError,
            format!(
                "Can't attach to process {pid}: it runs CPython, and x2 attaches only to x2 processes"
            ),
        );
    }
    let platform = if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    };
    rt.raise(
        Exc::RuntimeError,
        format!("Failed to find the x2 debugging channel in process {pid} on {platform} platform"),
    )
}

/// Connects to `pid` with the GIL released.
fn attach(rt: &mut Rt, pid: i32) -> PyResult<(UnixStream, bool)> {
    let opened = if let Ok(target) = u32::try_from(pid)
        && target > 0
    {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.allow_threads(move || open(target))
    } else {
        Err(io::Error::from(io::ErrorKind::NotFound))
    };
    opened.map_err(|error| attach_error(rt, pid, &error))
}

/// One request and its reply over `stream`, with the GIL released.
fn exchange(
    rt: &mut Rt,
    stream: UnixStream,
    request: Vec<u8>,
) -> (UnixStream, io::Result<Vec<u8>>) {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.allow_threads(move || {
        let mut stream = stream;
        let reply =
            channel::send(&mut stream, &request).and_then(|()| channel::receive(&mut stream));
        (stream, reply)
    })
}

/// The body of a successful reply; a failed one raises its `RuntimeError`.
fn reply_body(rt: &mut Rt, mut reply: Vec<u8>) -> PyResult<Vec<u8>> {
    match reply.first().copied() {
        Some(channel::OK) => {
            reply.remove(0);
            Ok(reply)
        }
        Some(channel::FAILED) => {
            let message = String::from_utf8_lossy(&reply[1..]).into_owned();
            Err(rt.raise(Exc::RuntimeError, message))
        }
        _ => Err(rt.raise(Exc::RuntimeError, "Malformed reply from the remote process")),
    }
}

// ---------------------------------------------------------------------------------------
// sys.remote_exec
// ---------------------------------------------------------------------------------------

static REMOTE_EXEC: Signature = Signature {
    name: "remote_exec",
    qualified: "sys.remote_exec",
    params: &["pid", "script"],
    positional_only: 0,
    positional: 2,
    required: 2,
};

/// `os.fsencode(value)` with `PyUnicode_FSConverter`'s embedded-NUL check.
fn fs_encode(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "os")?;
    let level = Value::int(0).expect("zero");
    let os = vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let name = intern::intern_static(&mut vm.rt, "fsencode")?;
    let fsencode = attribute::getattr(&mut vm.rt, os, name)?;
    let encoded = call::call(&mut vm.rt, fsencode, &[value], Value::NONE)?;
    let data = Gc::<bytes::Bytes>::downcast(encoded)
        .map(|data| bytes::as_bytes(&data).to_vec())
        .ok_or_else(|| {
            vm.rt
                .raise(Exc::TypeError, "os.fsencode() did not return bytes")
        })?;
    if data.contains(&0) {
        return Err(vm.rt.raise(Exc::ValueError, "embedded null byte"));
    }
    Ok(data)
}

/// `sys.remote_exec(pid, script)` (ADR 0122, CPython's `sys_remote_exec_impl`).
pub fn sys_remote_exec(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [pid, script] = clinic::bind(rt, &REMOTE_EXEC, args, names)?;
    let pid_number = clinic::c_int(rt, pid, 0)?;
    let path = fs_encode(rt, script)?;
    let pid = int::from_i64(rt, i64::from(pid_number))?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, "sys.remote_exec", &[pid, script])?;
    let c_path = CString::new(path.clone()).expect("checked for NUL");
    // SAFETY: `c_path` is NUL-terminated.
    if unsafe { libc::access(c_path.as_ptr(), libc::F_OK | libc::R_OK) } != 0 {
        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        return Err(match errno {
            libc::ENOENT => rt.raise(Exc::FileNotFoundError, "Script file does not exist"),
            libc::EACCES => rt.raise(Exc::PermissionError, "Script file cannot be read"),
            _ => super::posix::fd::raise_errno(rt, errno, Value::NONE),
        });
    }
    if !listener::enabled() {
        return Err(rt.raise(Exc::RuntimeError, "Remote debugging is not enabled"));
    }
    let (stream, remote_enabled) = attach(rt, pid_number)?;
    if !remote_enabled {
        return Err(rt.raise(
            Exc::RuntimeError,
            "Remote debugging is not enabled in the remote process",
        ));
    }
    if path.len() >= SCRIPT_PATH_SIZE {
        return Err(rt.raise(Exc::ValueError, "Debugger script path is too long"));
    }
    let mut request = vec![channel::EXEC];
    request.extend_from_slice(&path);
    let (_stream, reply) = exchange(rt, stream, request);
    let reply = reply.map_err(|error| io_failure(rt, pid_number, &error))?;
    reply_body(rt, reply)?;
    Ok(Value::NONE)
}

/// `sys.is_remote_debug_enabled()`.
pub fn sys_is_remote_debug_enabled(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::from_bool(listener::enabled()))
}

/// The error for a request whose connection broke: `ProcessLookupError` once the target is
/// gone (its socket removed), else `RuntimeError`.
fn io_failure(rt: &mut Rt, pid: i32, error: &io::Error) -> Raised {
    let gone = u32::try_from(pid).map_or(true, channel::gone);
    if gone {
        return super::posix::fd::raise_errno(rt, libc::ESRCH, Value::NONE);
    }
    rt.raise(
        Exc::RuntimeError,
        format!("Failed to communicate with the remote process {pid}: {error}"),
    )
}

// ---------------------------------------------------------------------------------------
// RemoteUnwinder
// ---------------------------------------------------------------------------------------

/// `RemoteUnwinderObject`: the connection and the options.
struct Unwinder {
    /// The connection; `None` before `__init__` and after it broke.
    stream: RefCell<Option<UnixStream>>,
    /// The target's pid.
    pid: Cell<i32>,
    /// What stack requests ask for.
    options: Cell<StackOptions>,
    /// `stats=True`.
    stats: Cell<bool>,
    /// `get_stack_trace` calls answered.
    samples: Cell<u64>,
    /// Requests sent.
    requests: Cell<u64>,
    /// Reply bytes received.
    bytes_read: Cell<u64>,
    /// Frames decoded.
    frames: Cell<u64>,
    /// `cache_frames=True`: frames equal to the previous sample's (counted from the
    /// outermost) are the previous sample's objects.
    cache_frames: Cell<bool>,
    /// The previous sample's frames of each thread: their contents and objects.
    cache: RefCell<FrameCache>,
}

/// Each thread's frames of the previous sample, by native thread id: every frame's encoded
/// contents and its `FrameInfo`.
type FrameCache = HashMap<u64, Vec<(Vec<u8>, Value)>>;

// SAFETY: `trace` reports the cached frame objects; dropping the payload closes the socket.
unsafe impl native::NativeObject for Unwinder {
    fn trace(&self, tracer: &mut gc::Tracer) {
        if let Ok(cache) = self.cache.try_borrow() {
            for frames in cache.values() {
                for &(_, frame) in frames {
                    tracer.value(frame);
                }
            }
        }
    }
}

fn unwinder(value: &Value) -> &Unwinder {
    native::get::<Unwinder>(value).expect("method descriptor validates the receiver")
}

fn unwinder_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ receives its class");
    native::alloc(
        rt,
        ty,
        Unwinder {
            stream: RefCell::new(None),
            pid: Cell::new(0),
            options: Cell::new(StackOptions::default()),
            stats: Cell::new(false),
            samples: Cell::new(0),
            requests: Cell::new(0),
            bytes_read: Cell::new(0),
            frames: Cell::new(0),
            cache_frames: Cell::new(false),
            cache: RefCell::new(HashMap::new()),
        },
    )
}

static INIT: Signature = Signature {
    name: "RemoteUnwinder",
    qualified: "_remote_debugging.RemoteUnwinder",
    params: &[
        "pid",
        "all_threads",
        "only_active_thread",
        "mode",
        "debug",
        "skip_non_matching_threads",
        "native",
        "gc",
        "opcodes",
        "cache_frames",
        "stats",
    ],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `RemoteUnwinder.__init__(pid, *, all_threads=False, only_active_thread=False, mode=0,
/// debug=False, skip_non_matching_threads=True, native=False, gc=False, opcodes=False,
/// cache_frames=False, stats=False)`.
fn unwinder_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [
        pid,
        all_threads,
        only_active_thread,
        mode,
        debug,
        skip_non_matching_threads,
        native,
        gc,
        opcodes,
        cache_frames,
        stats,
    ] = clinic::bind(rt, &INIT, args, names)?;
    let pid = clinic::c_int(rt, pid, 0)?;
    let all_threads = clinic::flag(rt, all_threads, false)?;
    let only_active_thread = clinic::flag(rt, only_active_thread, false)?;
    let mode = clinic::c_int(rt, mode, 0)?;
    // Accepted as CPython does; x2's answers do not depend on it (ADR 0122).
    clinic::flag(rt, debug, false)?;
    let skip_non_matching_threads = clinic::flag(rt, skip_non_matching_threads, true)?;
    let native = clinic::flag(rt, native, false)?;
    let gc = clinic::flag(rt, gc, false)?;
    let opcodes = clinic::flag(rt, opcodes, false)?;
    let cache_frames = clinic::flag(rt, cache_frames, false)?;
    let stats = clinic::flag(rt, stats, false)?;
    if all_threads && only_active_thread {
        return Err(rt.raise(
            Exc::ValueError,
            "all_threads and only_active_thread cannot both be True",
        ));
    }
    let (stream, _) = attach(rt, pid)?;
    let state = unwinder(&this);
    *state.stream.borrow_mut() = Some(stream);
    state.pid.set(pid);
    state.options.set(StackOptions {
        all_threads,
        only_active_thread,
        mode: u8::try_from(mode).unwrap_or(u8::MAX),
        skip_non_matching_threads,
        native,
        opcodes,
        gc,
    });
    state.stats.set(stats);
    state.cache_frames.set(cache_frames);
    state.cache.borrow_mut().clear();
    Ok(Value::NONE)
}

/// Sends `request` on the unwinder's connection and returns the reply's body.
fn request(rt: &mut Rt, this: Value, request: Vec<u8>) -> PyResult<Vec<u8>> {
    let state = unwinder(&this);
    let pid = state.pid.get();
    let Some(stream) = state.stream.borrow_mut().take() else {
        return Err(io_failure(
            rt,
            pid,
            &io::Error::from(io::ErrorKind::NotConnected),
        ));
    };
    let (stream, reply) = exchange(rt, stream, request);
    let state = unwinder(&this);
    state.requests.set(state.requests.get() + 1);
    let reply = match reply {
        Ok(reply) => {
            *state.stream.borrow_mut() = Some(stream);
            reply
        }
        Err(error) => return Err(io_failure(rt, pid, &error)),
    };
    state
        .bytes_read
        .set(state.bytes_read.get() + reply.len() as u64);
    reply_body(rt, reply)
}

/// Rebuilds result objects from a reply: its string table, then records.
struct Decoder<'a> {
    /// The reply after the string table.
    input: Reader<'a>,
    /// The table's strings, a list.
    strings: Gc<list::List>,
    /// `opcode.opmap.get`, when opcodes are reported.
    opmap: Option<Value>,
    /// Frames decoded.
    frames: u64,
    /// The encoded strings of the table.
    raw: Vec<&'a [u8]>,
    /// The unwinder whose frame cache thread records use, when caching.
    cache_owner: Option<Value>,
    /// The contents of the frames decoded since the current thread record began.
    keys: Vec<Vec<u8>>,
}

impl<'a> Decoder<'a> {
    /// Reads `reply`'s string table.
    fn new(
        rt: &mut Rt,
        reply: &'a [u8],
        opcodes: bool,
        cache_owner: Option<Value>,
    ) -> PyResult<Self> {
        let mut input = Reader::new(reply);
        let strings = list::from_slice(rt, &[])?;
        let strings = Gc::<list::List>::downcast(strings).expect("a new list");
        let count = input.u32().ok_or_else(|| malformed(rt))?;
        let mut raw = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let length = input.u32().ok_or_else(|| malformed(rt))? as usize;
            let encoded = input.bytes(length).ok_or_else(|| malformed(rt))?;
            raw.push(encoded);
            let text = if let Ok(text) = core::str::from_utf8(encoded) {
                string::from_str(rt, text)?
            } else {
                let points = remote::decode_wtf8(encoded).ok_or_else(|| malformed(rt))?;
                string::from_code_points(rt, &points)?
            };
            list::append(rt, strings, text)?;
        }
        let opmap = if opcodes { Some(opmap(rt)?) } else { None };
        Ok(Self {
            input,
            strings,
            opmap,
            frames: 0,
            raw,
            cache_owner,
            keys: Vec::new(),
        })
    }

    fn u8(&mut self, rt: &mut Rt) -> PyResult<u8> {
        self.input.u8().ok_or_else(|| malformed(rt))
    }

    fn u32(&mut self, rt: &mut Rt) -> PyResult<u32> {
        self.input.u32().ok_or_else(|| malformed(rt))
    }

    fn i32(&mut self, rt: &mut Rt) -> PyResult<i32> {
        self.input.i32().ok_or_else(|| malformed(rt))
    }

    fn int(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let value = self.input.u64().ok_or_else(|| malformed(rt))?;
        int::from_i128(rt, i128::from(value))
    }

    /// A string by index; `None` for [`remote::NO_STRING`].
    fn text(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let index = self.u32(rt)?;
        self.string(rt, index)
    }

    /// The string at `index` of the table; `None` for [`remote::NO_STRING`].
    fn string(&self, rt: &mut Rt, index: u32) -> PyResult<Value> {
        if index == remote::NO_STRING {
            return Ok(Value::NONE);
        }
        list::item_at(self.strings, index as usize).ok_or_else(|| malformed(rt))
    }

    /// Appends the contents of string `index` to a frame's cache key.
    fn key_string(&self, key: &mut Vec<u8>, index: u32) {
        let raw = self.raw.get(index as usize).copied().unwrap_or_default();
        key.extend_from_slice(&u32::try_from(raw.len()).unwrap_or(u32::MAX).to_le_bytes());
        key.extend_from_slice(raw);
    }

    /// One `FrameInfo`.
    fn frame(&mut self, rt: &mut Rt) -> PyResult<Value> {
        self.frames += 1;
        let kind = self.u8(rt)?;
        if kind != 1 {
            self.keys.push(vec![kind]);
            let filename = string::from_str(rt, "~")?;
            let marker = if kind == 2 { "<GC>" } else { "<native>" };
            let funcname = string::from_str(rt, marker)?;
            return new_struct(
                rt,
                &FRAME_INFO,
                &[filename, Value::NONE, funcname, Value::NONE],
            );
        }
        let file_index = self.u32(rt)?;
        let func_index = self.u32(rt)?;
        let mut key = vec![1];
        self.key_string(&mut key, file_index);
        self.key_string(&mut key, func_index);
        let filename = self.string(rt, file_index)?;
        let funcname = self.string(rt, func_index)?;
        let mut coordinates = [0; 4];
        for coordinate in &mut coordinates {
            *coordinate = self.i32(rt)?;
            key.extend_from_slice(&coordinate.to_le_bytes());
        }
        let location = if coordinates[0] == remote::NO_FRAME_LOCATION {
            Value::NONE
        } else {
            let coordinates =
                coordinates.map(|value| Value::int(i64::from(value)).expect("a small int"));
            new_struct(rt, &LOCATION_INFO, &coordinates)?
        };
        let op_index = self.u32(rt)?;
        self.key_string(&mut key, op_index);
        self.keys.push(key);
        let opname = self.string(rt, op_index)?;
        let opcode = if let Some(get) = self.opmap
            && !opname.is_none()
        {
            call::call(rt, get, &[opname], Value::NONE)?
        } else {
            Value::NONE
        };
        new_struct(rt, &FRAME_INFO, &[filename, location, funcname, opcode])
    }

    /// A list of records read by `item`, preceded by their count.
    fn list(
        &mut self,
        rt: &mut Rt,
        item: fn(&mut Self, &mut Rt) -> PyResult<Value>,
    ) -> PyResult<Value> {
        let count = self.u32(rt)?;
        let result = list::from_slice(rt, &[])?;
        let items = Gc::<list::List>::downcast(result).expect("a new list");
        for _ in 0..count {
            let value = item(self, rt)?;
            list::append(rt, items, value)?;
        }
        Ok(result)
    }

    /// One `ThreadInfo`.
    fn thread(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let tid = self.input.u64().ok_or_else(|| malformed(rt))?;
        let thread_id = int::from_i128(rt, i128::from(tid))?;
        let status = self.u32(rt)?;
        let status = Value::int(i64::from(status)).expect("a small int");
        self.keys.clear();
        let frames = self.list(rt, Self::frame)?;
        if let Some(owner) = self.cache_owner {
            let items = Gc::<list::List>::downcast(frames).expect("a frame list");
            reuse_cached(rt, owner, tid, core::mem::take(&mut self.keys), items);
        }
        new_struct(rt, &THREAD_INFO, &[thread_id, status, frames])
    }

    /// One `InterpreterInfo`.
    fn interpreter(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let id = self.input.i64().ok_or_else(|| malformed(rt))?;
        let id = int::from_i64(rt, id)?;
        let threads = self.list(rt, Self::thread)?;
        new_struct(rt, &INTERPRETER_INFO, &[id, threads])
    }

    /// One `CoroInfo`.
    fn coroutine(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let frames = self.list(rt, Self::frame)?;
        let task = self.int(rt)?;
        new_struct(rt, &CORO_INFO, &[frames, task])
    }

    /// One `TaskInfo`.
    fn task(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let id = self.int(rt)?;
        let name = self.text(rt)?;
        let stack = self.list(rt, Self::coroutine)?;
        let awaited_by = self.list(rt, Self::coroutine)?;
        new_struct(rt, &TASK_INFO, &[id, name, stack, awaited_by])
    }

    /// One `AwaitedInfo`.
    fn awaited(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let thread_id = self.int(rt)?;
        let tasks = self.list(rt, Self::task)?;
        new_struct(rt, &AWAITED_INFO, &[thread_id, tasks])
    }
}

/// The frame cache of `owner` (an unwinder made with `cache_frames=True`) for thread `tid`:
/// the frames of `items` whose contents `keys` equal the previous sample's, counted from the
/// outermost, become the previous sample's objects; then this sample is remembered.
fn reuse_cached(rt: &Rt, owner: Value, tid: u64, keys: Vec<Vec<u8>>, items: Gc<list::List>) {
    let state = unwinder(&owner);
    let count = keys.len().min(list::len(items));
    if let Some(previous) = state.cache.borrow().get(&tid) {
        for back in 1..=count.min(previous.len()) {
            let (key, frame) = &previous[previous.len() - back];
            if keys[count - back] != *key {
                break;
            }
            // SAFETY: `count - back` is below the list's length.
            unsafe { list::set_item_unchecked(rt, items, count - back, *frame) };
        }
    }
    let entries: Vec<(Vec<u8>, Value)> = keys
        .into_iter()
        .take(count)
        .enumerate()
        .map(|(index, key)| (key, list::item_at(items, index).unwrap_or(Value::NONE)))
        .collect();
    rt.barrier_object(object_of(owner).expect("an unwinder object"));
    state.cache.borrow_mut().insert(tid, entries);
}

fn malformed(rt: &mut Rt) -> Raised {
    rt.raise(Exc::RuntimeError, "Malformed reply from the remote process")
}

/// `opcode.opmap.get` (`opmap` is a `frozendict`).
fn opmap(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "opcode")?;
    let level = Value::int(0).expect("zero");
    let module = vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let name = intern::intern_static(&mut vm.rt, "opmap")?;
    let opmap = attribute::getattr(&mut vm.rt, module, name)?;
    let name = intern::intern_static(&mut vm.rt, "get")?;
    attribute::getattr(&mut vm.rt, opmap, name)
}

fn new_struct(rt: &mut Rt, key: &'static TypeKey, values: &[Value]) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let ty = unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_remote_debugging registers its types");
    structseq::new(rt, ty, values)
}

/// What a reply holds: a list of `InterpreterInfo`s or of `AwaitedInfo`s.
#[derive(Clone, Copy)]
enum Shape {
    /// `get_stack_trace`.
    Interpreters,
    /// `get_all_awaited_by`, `get_async_stack_trace`.
    Awaited,
}

/// Sends a request and decodes its reply as `shape`.
fn decode_request(
    rt: &mut Rt,
    this: Value,
    payload: Vec<u8>,
    opcodes: bool,
    shape: Shape,
) -> PyResult<Value> {
    let reply = request(rt, this, payload)?;
    let cache_owner = unwinder(&this).cache_frames.get().then_some(this);
    let mut decoder = Decoder::new(rt, &reply, opcodes, cache_owner)?;
    let result = match shape {
        Shape::Interpreters => decoder.list(rt, Decoder::interpreter)?,
        Shape::Awaited => decoder.list(rt, Decoder::awaited)?,
    };
    let state = unwinder(&this);
    state.frames.set(state.frames.get() + decoder.frames);
    Ok(result)
}

fn get_stack_trace(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let options = unwinder(&this).options.get();
    let mut payload = vec![channel::STACK];
    options.encode(&mut payload);
    let result = decode_request(rt, this, payload, options.opcodes, Shape::Interpreters)?;
    let state = unwinder(&this);
    state.samples.set(state.samples.get() + 1);
    Ok(result)
}

fn get_all_awaited_by(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let opcodes = unwinder(&this).options.get().opcodes;
    let payload = vec![channel::AWAITED, u8::from(opcodes)];
    decode_request(rt, this, payload, opcodes, Shape::Awaited)
}

fn get_async_stack_trace(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let opcodes = unwinder(&this).options.get().opcodes;
    let payload = vec![channel::ASYNC_STACK, u8::from(opcodes)];
    decode_request(rt, this, payload, opcodes, Shape::Awaited)
}

/// `pause_threads()`/`resume_threads()`: whether the state changed.
fn pause_request(rt: &mut Rt, this: Value, tag: u8) -> PyResult<Value> {
    let body = request(rt, this, vec![tag])?;
    Ok(Value::from_bool(body.first() == Some(&1)))
}

fn pause_threads(rt: &mut Rt, this: Value) -> PyResult<Value> {
    pause_request(rt, this, channel::PAUSE)
}

fn resume_threads(rt: &mut Rt, this: Value) -> PyResult<Value> {
    pause_request(rt, this, channel::RESUME)
}

fn get_stats(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = unwinder(&this);
    if !state.stats.get() {
        return Err(rt.raise(
            Exc::RuntimeError,
            "Statistics collection was not enabled. Create RemoteUnwinder with stats=True to collect statistics.",
        ));
    }
    let counters = [
        ("total_samples", state.samples.get()),
        ("frame_cache_hits", 0),
        ("frame_cache_misses", 0),
        ("frame_cache_partial_hits", 0),
        ("frames_read_from_cache", 0),
        ("frames_read_from_memory", state.frames.get()),
        ("memory_reads", state.requests.get()),
        ("memory_bytes_read", state.bytes_read.get()),
        ("code_object_cache_hits", 0),
        ("code_object_cache_misses", 0),
        ("stale_cache_invalidations", 0),
        ("batched_read_attempts", 0),
        ("batched_read_successes", 0),
        ("batched_read_misses", 0),
        ("batched_read_segments_requested", 0),
        ("batched_read_segments_completed", 0),
    ];
    let result = dict::new(rt)?;
    let table = Gc::<dict::Dict>::downcast(result).expect("a new dict");
    for (name, value) in counters {
        let key = intern::intern_static(rt, name)?;
        let value = int::from_i128(rt, i128::from(value))?;
        dict::setitem(rt, table, key, value)?;
    }
    for name in [
        "frame_cache_hit_rate",
        "code_object_cache_hit_rate",
        "batched_read_success_rate",
        "batched_read_segment_completion_rate",
    ] {
        let key = intern::intern_static(rt, name)?;
        dict::setitem(rt, table, key, Value::from_f64(0.0))?;
    }
    Ok(result)
}

// ---------------------------------------------------------------------------------------
// GC statistics
// ---------------------------------------------------------------------------------------

/// `GCMonitorObject`: the connection to the monitored process.
struct Monitor {
    /// The connection; `None` before `__init__` and after it broke.
    stream: RefCell<Option<UnixStream>>,
    /// The target's pid.
    pid: Cell<i32>,
}

// SAFETY: the payload holds no Python values; dropping it closes the socket.
unsafe impl native::NativeObject for Monitor {}

fn monitor(value: &Value) -> &Monitor {
    native::get::<Monitor>(value).expect("method descriptor validates the receiver")
}

fn monitor_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ receives its class");
    native::alloc(
        rt,
        ty,
        Monitor {
            stream: RefCell::new(None),
            pid: Cell::new(0),
        },
    )
}

static MONITOR_INIT: Signature = Signature {
    name: "GCMonitor",
    qualified: "_remote_debugging.GCMonitor",
    params: &["pid", "debug"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `GCMonitor.__init__(pid, *, debug=False)`.
fn monitor_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, debug] = clinic::bind(rt, &MONITOR_INIT, args, names)?;
    let pid = clinic::c_int(rt, pid, 0)?;
    // Accepted as CPython does; x2's answers do not depend on it (ADR 0122).
    clinic::flag(rt, debug, false)?;
    let (stream, _) = attach(rt, pid)?;
    let state = monitor(&this);
    *state.stream.borrow_mut() = Some(stream);
    state.pid.set(pid);
    Ok(Value::NONE)
}

static MONITOR_GET_GC_STATS: Signature = Signature {
    name: "get_gc_stats",
    qualified: "_remote_debugging.GCMonitor.get_gc_stats",
    params: &["all_interpreters"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

/// `GCMonitor.get_gc_stats(all_interpreters=False)`.
fn monitor_get_gc_stats(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [all_interpreters] = clinic::bind(rt, &MONITOR_GET_GC_STATS, args, names)?;
    let all_interpreters = clinic::flag(rt, all_interpreters, false)?;
    let state = monitor(&this);
    let pid = state.pid.get();
    let Some(stream) = state.stream.borrow_mut().take() else {
        return Err(io_failure(
            rt,
            pid,
            &io::Error::from(io::ErrorKind::NotConnected),
        ));
    };
    let (stream, reply) = exchange(rt, stream, gc_stats_request(all_interpreters));
    let reply = reply.map_err(|error| io_failure(rt, pid, &error))?;
    *monitor(&this).stream.borrow_mut() = Some(stream);
    decode_gc_stats(rt, reply)
}

static GET_GC_STATS: Signature = Signature {
    name: "get_gc_stats",
    qualified: "_remote_debugging.get_gc_stats",
    params: &["pid", "all_interpreters"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `get_gc_stats(pid, *, all_interpreters=False)`: one request on a connection of its own.
fn get_gc_stats(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, all_interpreters] = clinic::bind(rt, &GET_GC_STATS, args, names)?;
    let pid = clinic::c_int(rt, pid, 0)?;
    let all_interpreters = clinic::flag(rt, all_interpreters, false)?;
    let (stream, _) = attach(rt, pid)?;
    let (_, reply) = exchange(rt, stream, gc_stats_request(all_interpreters));
    let reply = reply.map_err(|error| io_failure(rt, pid, &error))?;
    decode_gc_stats(rt, reply)
}

/// The `GC_STATS` request.
fn gc_stats_request(all_interpreters: bool) -> Vec<u8> {
    vec![channel::GC_STATS, u8::from(all_interpreters)]
}

/// The `GCStatsInfo` list of a `GC_STATS` reply (the listener's `write_gc_log` records).
fn decode_gc_stats(rt: &mut Rt, reply: Vec<u8>) -> PyResult<Value> {
    let body = reply_body(rt, reply)?;
    let mut input = Reader::new(&body);
    // The reply's string table is empty: records hold numbers only.
    if input.u32() != Some(0) {
        return Err(malformed(rt));
    }
    let count = input.u32().ok_or_else(|| malformed(rt))?;
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("a new list");
    for _ in 0..count {
        let generation = input.u8().ok_or_else(|| malformed(rt))?;
        let iid = input.i64().ok_or_else(|| malformed(rt))?;
        let ts_start = input.i64().ok_or_else(|| malformed(rt))?;
        let ts_stop = input.i64().ok_or_else(|| malformed(rt))?;
        let mut counts = [0_u64; 5];
        for slot in &mut counts {
            *slot = input.u64().ok_or_else(|| malformed(rt))?;
        }
        let duration = f64::from_bits(input.u64().ok_or_else(|| malformed(rt))?);
        let mut values = [Value::NONE; 10];
        values[0] = Value::int(i64::from(generation)).expect("a generation");
        values[1] = int::from_i64(rt, iid)?;
        values[2] = int::from_i64(rt, ts_start)?;
        values[3] = int::from_i64(rt, ts_stop)?;
        for (slot, &count) in values[4..9].iter_mut().zip(&counts) {
            *slot = int::from_i128(rt, i128::from(count))?;
        }
        values[9] = Value::from_f64(duration);
        let item = new_struct(rt, &GC_STATS_INFO, &values)?;
        list::append(rt, items, item)?;
    }
    Ok(result)
}

static MONITOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(monitor_new)),
    MethodDef::method("__init__", NativeFn::Keywords(monitor_init)).with_doc(
        "__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See help(type(self)) for accurate signature.",
    ),
    MethodDef::method("get_gc_stats", NativeFn::Keywords(monitor_get_gc_stats))
        .with_doc(docs::MONITOR_GET_GC_STATS),
];

static UNWINDER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(unwinder_new)),
    MethodDef::method("__init__", NativeFn::Keywords(unwinder_init)).with_doc(
        "__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See help(type(self)) for accurate signature.",
    ),
    MethodDef::method("get_stack_trace", NativeFn::NoArgs(get_stack_trace))
        .with_doc(docs::GET_STACK_TRACE),
    MethodDef::method("get_all_awaited_by", NativeFn::NoArgs(get_all_awaited_by))
        .with_doc(docs::GET_ALL_AWAITED_BY),
    MethodDef::method("get_async_stack_trace", NativeFn::NoArgs(get_async_stack_trace))
        .with_doc(docs::GET_ASYNC_STACK_TRACE),
    MethodDef::method("get_stats", NativeFn::NoArgs(get_stats)).with_doc(docs::GET_STATS),
    MethodDef::method("pause_threads", NativeFn::NoArgs(pause_threads))
        .with_doc(docs::PAUSE_THREADS),
    MethodDef::method("resume_threads", NativeFn::NoArgs(resume_threads))
        .with_doc(docs::RESUME_THREADS),
];

// ---------------------------------------------------------------------------------------
// Module functions
// ---------------------------------------------------------------------------------------

static IS_PYTHON_PROCESS: Signature = Signature {
    name: "is_python_process",
    qualified: "_remote_debugging.is_python_process",
    params: &["pid"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `is_python_process(pid)`: whether `pid` answers on x2's debugging channel.
fn is_python_process(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid] = clinic::bind(rt, &IS_PYTHON_PROCESS, args, names)?;
    let pid = clinic::c_int(rt, pid, 0)?;
    let found = if let Ok(target) = u32::try_from(pid)
        && target > 0
    {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.allow_threads(move || open(target).is_ok())
    } else {
        false
    };
    Ok(Value::from_bool(found))
}

static GET_CHILD_PIDS: Signature = Signature {
    name: "get_child_pids",
    qualified: "_remote_debugging.get_child_pids",
    params: &["pid", "recursive"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// Every process's parent: `(pid, parent pid)` pairs.
fn parents() -> io::Result<Vec<(u32, u32)>> {
    #[cfg(target_os = "linux")]
    {
        let mut pairs = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
                continue;
            };
            // `pid (comm) S ppid ...`: the name may hold parentheses.
            let Some(close) = stat.iter().rposition(|&byte| byte == b')') else {
                continue;
            };
            let rest = String::from_utf8_lossy(&stat[close + 1..]);
            if let Some(parent) = rest
                .split_ascii_whitespace()
                .nth(1)
                .and_then(|field| field.parse::<u32>().ok())
            {
                pairs.push((pid, parent));
            }
        }
        Ok(pairs)
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: a null buffer asks for the number of processes.
        let count = unsafe { libc::proc_listallpids(core::ptr::null_mut(), 0) };
        let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
        let mut pids = vec![0 as libc::pid_t; count + 64];
        let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>())
            .unwrap_or(libc::c_int::MAX);
        // SAFETY: `pids` is writable for `bytes` bytes.
        let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let found = usize::try_from(found).map_err(|_| io::Error::last_os_error())?;
        pids.truncate(found.min(pids.len()));
        let mut pairs = Vec::with_capacity(pids.len());
        for pid in pids {
            // SAFETY: an all-zero `proc_bsdinfo` is a valid value of plain integers.
            let mut info: libc::proc_bsdinfo = unsafe { core::mem::zeroed() };
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            // SAFETY: `info` is writable for `size` bytes.
            let written = unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
            };
            if written == size {
                pairs.push((pid.unsigned_abs(), info.pbi_ppid));
            }
        }
        Ok(pairs)
    }
}

/// `get_child_pids(pid, *, recursive=True)`.
fn get_child_pids(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, recursive] = clinic::bind(rt, &GET_CHILD_PIDS, args, names)?;
    let pid = clinic::c_int(rt, pid, 0)?;
    let recursive = clinic::flag(rt, recursive, true)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let pairs = unsafe { VmThread::from_rt(rt) }
        .allow_threads(parents)
        .map_err(|error| {
            let errno = error.raw_os_error().unwrap_or(libc::EIO);
            super::posix::fd::raise_errno(rt, errno, Value::NONE)
        })?;
    let mut pairs = pairs;
    pairs.sort_unstable();
    let mut found: Vec<u32> = Vec::new();
    let mut frontier = vec![pid.unsigned_abs()];
    while let Some(parent) = frontier.pop() {
        for &(child, of) in &pairs {
            if of == parent && child != parent && !found.contains(&child) {
                found.push(child);
                if recursive {
                    frontier.push(child);
                }
            }
        }
    }
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("a new list");
    for child in found {
        let value = Value::int(i64::from(child)).expect("a pid");
        list::append(rt, items, value)?;
    }
    Ok(result)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("get_child_pids", NativeFn::Keywords(get_child_pids))
        .with_doc(docs::GET_CHILD_PIDS),
    MethodDef::method("is_python_process", NativeFn::Keywords(is_python_process))
        .with_doc(docs::IS_PYTHON_PROCESS),
    MethodDef::method("get_gc_stats", NativeFn::Keywords(get_gc_stats))
        .with_doc(docs::GET_GC_STATS),
];

fn install_types(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "RemoteUnwinder",
            module: "_remote_debugging",
            doc: Some(docs::UNWINDER),
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: UNWINDER_METHODS,
        },
        &[],
    )?;
    vm.register_type(&UNWINDER_TYPE, ty);
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "GCMonitor",
            module: "_remote_debugging",
            doc: Some(docs::GC_MONITOR),
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: MONITOR_METHODS,
        },
        &[],
    )?;
    vm.register_type(&GC_MONITOR_TYPE, ty);
    for &(key, name, doc, fields) in STRUCTS {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name,
                module: "_remote_debugging",
                doc: Some(doc),
                fields,
                n_in_sequence: fields.len(),
                constructible: true,
            },
        )?;
        vm.register_type(key, ty);
    }
    Ok(())
}

/// Creates `_remote_debugging`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&UNWINDER_TYPE).is_none() {
        install_types(vm)?;
    }
    let module = crate::module::new(vm, "_remote_debugging")?;
    let ty = vm
        .registered_type(&UNWINDER_TYPE)
        .expect("installed above")
        .value(&vm.rt);
    crate::module::add(vm, module, "RemoteUnwinder", ty)?;
    let ty = vm
        .registered_type(&GC_MONITOR_TYPE)
        .expect("installed above")
        .value(&vm.rt);
    crate::module::add(vm, module, "GCMonitor", ty)?;
    for &(key, name, _, _) in STRUCTS {
        let ty = vm
            .registered_type(key)
            .expect("installed above")
            .value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    for &(name, value) in CONSTANTS {
        let value = Value::int(i64::from(value)).expect("a small int");
        crate::module::add(vm, module, name, value)?;
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    binary::install(vm, module)?;
    Ok(module)
}
