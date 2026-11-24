//! The target's side of remote debugging (ADR 0122).
//!
//! It holds the wire format client and target share, the read-only walk of an interpreter's
//! threads, frames and coroutine `await` chains that a remote-debugging inspector runs while
//! it holds the GIL ([`crate::gil::Gil::inspect`]), and the mailbox through which
//! `sys.remote_exec` hands a script to the main thread.
//!
//! Nothing in the walk allocates on the heap, runs Python or writes to the interpreter: the
//! inspector holds the GIL without a thread state, so every Python thread is parked at a safe
//! point with its frames published (the last holder's in the active slot, the others' in their
//! saved slots).

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use abi::{FUNC_SLOT, FrameInfo, FrameKind, FrameRet, INFO_SLOT, Ins, RET_SLOT, Thread, Value};
use objects::string::{self, Str};
use objects::{Gc, attribute, bytes, dict, intern};

use crate::code::Code;
use crate::frame::{INFO_NATIVE_RESUMER, caller_of, header};
use crate::function::Function;
use crate::generator::{AnyGen, GenKind, GenState};
use crate::registry::StateKey;
use crate::state::{Interpreter, VmThread};
use crate::threads::{ThreadKind, ThreadState};
use crate::{call, import, interpreters, traceback};

/// `_remote_debugging.THREAD_STATUS_HAS_GIL`.
pub const STATUS_HAS_GIL: u32 = 1;
/// `_remote_debugging.THREAD_STATUS_ON_CPU`.
pub const STATUS_ON_CPU: u32 = 2;
/// `_remote_debugging.THREAD_STATUS_UNKNOWN`.
pub const STATUS_UNKNOWN: u32 = 4;
/// `_remote_debugging.THREAD_STATUS_GIL_REQUESTED`.
pub const STATUS_GIL_REQUESTED: u32 = 8;
/// `_remote_debugging.THREAD_STATUS_HAS_EXCEPTION`.
pub const STATUS_HAS_EXCEPTION: u32 = 16;
/// `_remote_debugging.THREAD_STATUS_MAIN_THREAD`.
pub const STATUS_MAIN_THREAD: u32 = 32;

/// `profiling.sampling`'s wall-clock mode: every thread, no CPU state.
pub const MODE_WALL: u8 = 0;
/// CPU mode: threads the OS runs.
pub const MODE_CPU: u8 = 1;
/// GIL mode: the thread holding the GIL.
pub const MODE_GIL: u8 = 2;
/// All mode: every thread, with CPU state.
pub const MODE_ALL: u8 = 3;
/// Exception mode: threads handling an exception.
pub const MODE_EXCEPTION: u8 = 4;

/// The string index that stands for "no string" (a missing opcode name).
pub const NO_STRING: u32 = u32::MAX;

/// The most frames a [`Frames`] walk yields: a guard against a corrupt caller chain.
const MAX_CHAIN: usize = 1 << 16;

/// CPython's `MAX_FRAME_CHAIN_DEPTH`: a stack, async stack or `await` chain with more frames
/// fails the request, as CPython's remote reader does.
pub const MAX_FRAME_CHAIN_DEPTH: usize = 1024 + 512;

/// The longest file name or qualified name a frame reports (CPython reads at most 1024).
const NAME_LIMIT: usize = 1024;

/// CPython's limit for reading a code object's location table.
const MAX_LINETABLE_SIZE: usize = 64 * 1024;

/// First coordinate of a frame whose metadata was unavailable (`FrameInfo.location` is `None`).
///
/// This wire value is distinct from `-1`, the coordinate inside a `LocationInfo` with no span.
pub const NO_FRAME_LOCATION: i32 = i32::MIN;

/// The CPython 3.15 opcode name `dis` gives the instruction covering a word of a code object
/// (ADR 0094); `_remote_debugging`'s `opcodes=True` reports it.
pub type OpnameAt = fn(Gc<Code>, u32) -> Option<&'static str>;

/// A reply under construction: a string table, filled as strings are first used, and a body
/// that refers to strings by index. [`Self::finish`] puts the table first.
#[derive(Debug, Default)]
pub struct Writer {
    /// Encoded strings: a `u32` length and WTF-8 bytes each.
    strings: Vec<u8>,
    /// How many strings the table holds.
    count: u32,
    /// Index of each `str` object already in the table, by its value bits.
    values: HashMap<u64, u32>,
    /// Index of each literal already in the table.
    literals: HashMap<&'static str, u32>,
    /// Metadata size decisions for code that needed counting, shared by frames in this reply.
    oversized_linetables: HashMap<usize, bool>,
    /// The body.
    body: Vec<u8>,
}

impl Writer {
    /// An empty reply.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a byte.
    pub fn u8(&mut self, value: u8) {
        self.body.push(value);
    }

    /// Appends a little-endian `u32`.
    pub fn u32(&mut self, value: u32) {
        self.body.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a little-endian `i32`.
    pub fn i32(&mut self, value: i32) {
        self.body.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a little-endian `u64`.
    pub fn u64(&mut self, value: u64) {
        self.body.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a little-endian `i64`.
    pub fn i64(&mut self, value: i64) {
        self.body.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends a `u32` to fill in later ([`Self::patch`]); returns where it is.
    pub fn placeholder(&mut self) -> usize {
        let at = self.body.len();
        self.u32(0);
        at
    }

    /// Fills in the `u32` that [`Self::placeholder`] reserved at `at`.
    pub fn patch(&mut self, at: usize, value: u32) {
        self.body[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// Appends the string index of `value`, [`NO_STRING`] when it is not a `str`.
    pub fn text(&mut self, value: Value) {
        let Some(text) = Gc::<Str>::downcast(value) else {
            self.u32(NO_STRING);
            return;
        };
        let index = if let Some(&index) = self.values.get(&value.to_bits()) {
            index
        } else {
            let mut encoded = Vec::with_capacity(string::len(text));
            for point in string::code_points(text) {
                push_wtf8(&mut encoded, point);
            }
            let index = self.add_string(&encoded);
            self.values.insert(value.to_bits(), index);
            index
        };
        self.u32(index);
    }

    /// Appends the string index of `value` cut to its first `limit` code points (CPython's
    /// bounded remote string reads), [`NO_STRING`] when it is not a `str`.
    pub fn text_limited(&mut self, value: Value, limit: usize) {
        match Gc::<Str>::downcast(value) {
            Some(text) if string::len(text) > limit => {
                let mut encoded = Vec::with_capacity(limit);
                for point in string::code_points(text).take(limit) {
                    push_wtf8(&mut encoded, point);
                }
                let index = self.add_string(&encoded);
                self.u32(index);
            }
            _ => self.text(value),
        }
    }

    /// Appends the string index of a literal.
    pub fn literal(&mut self, text: &'static str) {
        let index = if let Some(&index) = self.literals.get(text) {
            index
        } else {
            let index = self.add_string(text.as_bytes());
            self.literals.insert(text, index);
            index
        };
        self.u32(index);
    }

    /// Appends the string index of `text`, a string made for this reply.
    pub fn string(&mut self, text: &str) {
        let index = self.add_string(text.as_bytes());
        self.u32(index);
    }

    /// Adds encoded bytes to the string table; returns their index.
    fn add_string(&mut self, encoded: &[u8]) -> u32 {
        let length = u32::try_from(encoded.len()).unwrap_or(u32::MAX);
        self.strings.extend_from_slice(&length.to_le_bytes());
        self.strings.extend_from_slice(&encoded[..length as usize]);
        self.count += 1;
        self.count - 1
    }

    /// The finished reply: the string count, the strings, then the body.
    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.strings.len() + self.body.len());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.strings);
        out.extend_from_slice(&self.body);
        out
    }
}

/// Appends code point `point` in WTF-8 (UTF-8 that also encodes lone surrogates).
fn push_wtf8(out: &mut Vec<u8>, point: u32) {
    match point {
        0..0x80 => out.push(point as u8),
        0x80..0x800 => {
            out.extend_from_slice(&[0xc0 | (point >> 6) as u8, 0x80 | (point & 0x3f) as u8]);
        }
        0x800..0x1_0000 => out.extend_from_slice(&[
            0xe0 | (point >> 12) as u8,
            0x80 | ((point >> 6) & 0x3f) as u8,
            0x80 | (point & 0x3f) as u8,
        ]),
        _ => out.extend_from_slice(&[
            0xf0 | (point >> 18) as u8,
            0x80 | ((point >> 12) & 0x3f) as u8,
            0x80 | ((point >> 6) & 0x3f) as u8,
            0x80 | (point & 0x3f) as u8,
        ]),
    }
}

/// The code points of WTF-8 `bytes` ([`push_wtf8`]'s inverse); `None` when malformed.
pub fn decode_wtf8(bytes: &[u8]) -> Option<Vec<u32>> {
    let mut points = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let first = u32::from(bytes[at]);
        let (length, initial) = match first {
            0..0x80 => (1, first),
            0xc0..0xe0 => (2, first & 0x1f),
            0xe0..0xf0 => (3, first & 0x0f),
            0xf0..0xf8 => (4, first & 0x07),
            _ => return None,
        };
        let tail = bytes.get(at + 1..at + length)?;
        let mut point = initial;
        for &byte in tail {
            if byte & 0xc0 != 0x80 {
                return None;
            }
            point = (point << 6) | u32::from(byte & 0x3f);
        }
        points.push(point);
        at += length;
    }
    Some(points)
}

/// Reads what a [`Writer`] or the request encoder wrote, in order.
#[derive(Debug)]
pub struct Reader<'a> {
    /// The message.
    data: &'a [u8],
    /// The next byte to read.
    at: usize,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `data`.
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    /// The next `N` bytes.
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes = self.data.get(self.at..self.at + N)?;
        self.at += N;
        bytes.try_into().ok()
    }

    /// The next byte.
    pub fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|[byte]| byte)
    }

    /// The next little-endian `u32`.
    pub fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    /// The next little-endian `i32`.
    pub fn i32(&mut self) -> Option<i32> {
        self.take().map(i32::from_le_bytes)
    }

    /// The next little-endian `u64`.
    pub fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_le_bytes)
    }

    /// The next little-endian `i64`.
    pub fn i64(&mut self) -> Option<i64> {
        self.take().map(i64::from_le_bytes)
    }

    /// The next `length` bytes.
    pub fn bytes(&mut self, length: usize) -> Option<&'a [u8]> {
        let bytes = self.data.get(self.at..self.at.checked_add(length)?)?;
        self.at += length;
        Some(bytes)
    }

    /// The bytes not read yet.
    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.at.min(self.data.len())..]
    }
}

/// What a stack request asks for: `RemoteUnwinder`'s options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StackOptions {
    /// Every thread, not only the main one.
    pub all_threads: bool,
    /// Only the thread that held the GIL.
    pub only_active_thread: bool,
    /// The profiling mode ([`MODE_WALL`] …).
    pub mode: u8,
    /// Leave out threads that do not match the mode.
    pub skip_non_matching_threads: bool,
    /// Mark native callers with `<native>` frames.
    pub native: bool,
    /// Report each frame's opcode name.
    pub opcodes: bool,
    /// Mark the frame that started a collection's finalizers with a `<GC>` frame.
    pub gc: bool,
}

impl StackOptions {
    /// Encodes the options into a request.
    pub fn encode(self, out: &mut Vec<u8>) {
        let flags = u8::from(self.all_threads)
            | u8::from(self.only_active_thread) << 1
            | u8::from(self.skip_non_matching_threads) << 2
            | u8::from(self.native) << 3
            | u8::from(self.opcodes) << 4
            | u8::from(self.gc) << 5;
        out.extend_from_slice(&[flags, self.mode]);
    }

    /// Decodes what [`Self::encode`] wrote.
    pub fn decode(input: &mut Reader<'_>) -> Option<Self> {
        let flags = input.u8()?;
        let mode = input.u8()?;
        Some(Self {
            all_threads: flags & 1 != 0,
            only_active_thread: flags & 2 != 0,
            skip_non_matching_threads: flags & 4 != 0,
            native: flags & 8 != 0,
            opcodes: flags & 16 != 0,
            gc: flags & 32 != 0,
            mode,
        })
    }
}

/// One registered thread as the inspector sees it.
#[derive(Clone, Copy, Debug)]
pub struct ThreadView {
    /// Its state.
    state: *const ThreadState,
    /// Its innermost frame's `BASE`.
    base: *mut Value,
    /// The instruction that frame executes; null when no Python frame runs.
    pc: *const Ins,
}

impl ThreadView {
    /// The address of its state (what [`crate::gil::Gil::inspect`] reports as the holder).
    pub fn address(&self) -> usize {
        self.state.addr()
    }

    /// `threading.get_native_id()` of its OS thread.
    pub const fn native_id(&self) -> u64 {
        // SAFETY: registered states stay registered while the inspector holds the GIL.
        unsafe { (*self.state).native_id() }
    }

    /// `threading.get_ident()` of its OS thread.
    pub fn ident(&self) -> u64 {
        // SAFETY: as in `native_id`.
        unsafe { (*self.state).ident() }
    }

    /// Whether it is the interpreter's main thread.
    pub fn is_main(&self) -> bool {
        // SAFETY: as in `native_id`.
        unsafe { (*self.state).kind() == ThreadKind::Main }
    }

    /// The thread's value of the per-thread native-module state `key`; `UNBOUND` when unset.
    pub fn value(&self, key: &'static StateKey) -> Value {
        let Some(slot) = key.slot() else {
            return Value::UNBOUND;
        };
        // SAFETY: as in `native_id`; per-thread tables live in the states, also the active one's.
        let states: &[Value] = unsafe { &(*self.state).states };
        states.get(slot).copied().unwrap_or(Value::UNBOUND)
    }

    /// Whether the thread handles an exception (`sys.exception()` is not `None` on it).
    pub fn has_exception(&self) -> bool {
        // SAFETY: the inspection GIL keeps the block and exception chain live.
        unsafe {
            !(*ThreadState::context(self.state))
                .handled_exception()
                .is_none()
        }
    }

    /// Its Python frames, innermost first.
    pub fn frames(&self) -> Frames {
        Frames {
            next: (!self.pc.is_null() && self.ident() != 0).then_some((self.base, self.pc)),
            depth: 0,
        }
    }
}

/// The registered threads of `vm`, newest first.
///
/// # Safety
/// The caller holds `vm`'s GIL as an inspector ([`crate::gil::Gil::inspect`]) for as long as
/// it uses the views.
pub unsafe fn threads(vm: &Interpreter) -> Vec<ThreadView> {
    let mut views = Vec::new();
    let mut state = vm.threads().head();
    while !state.is_null() {
        // SAFETY: caller contract: registered states stay put; a state other than the active
        // one has published its frames in the same stable block.
        let (base, pc, next) = unsafe {
            let th = &*(*state).thread();
            (th.base, th.pc, (*state).next())
        };
        views.push(ThreadView { state, base, pc });
        state = next;
    }
    views
}

/// One live Python frame of a thread.
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    /// Its `BASE`.
    pub base: *mut Value,
    /// The function it runs.
    pub function: Gc<Function>,
    /// The word it executes (the call it is in, for every frame but the innermost).
    pub offset: u32,
    /// Whether native code entered it (a `<native>` frame goes below it).
    pub native_caller: bool,
    /// The generator whose `GEN` frame it is, if any.
    pub generator: Option<Value>,
}

/// A thread's frames from the innermost outwards ([`ThreadView::frames`]).
#[derive(Debug)]
pub struct Frames {
    /// The next frame's `BASE` and PC.
    next: Option<(*mut Value, *const Ins)>,
    /// Frames yielded so far.
    depth: usize,
}

impl Frames {
    /// Walks an active frame and its callers. The caller must hold the GIL and keep this
    /// frame, its PC, and its callers live until the iterator is dropped.
    pub(crate) unsafe fn from_active(base: *mut Value, pc: *const Ins) -> Self {
        Self {
            next: (!pc.is_null() && !base.is_null()).then_some((base, pc)),
            depth: 0,
        }
    }
}

impl Iterator for Frames {
    type Item = Frame;

    fn next(&mut self) -> Option<Frame> {
        let (base, pc) = self.next?;
        self.depth += 1;
        // SAFETY: `base` is a published frame or a caller reached from it; the inspector
        // holds the GIL, so the thread's frames stay in place.
        let function = unsafe { header(base, FUNC_SLOT) };
        let Some(function) = Gc::<Function>::exact(function).filter(|_| self.depth <= MAX_CHAIN)
        else {
            self.next = None;
            return None;
        };
        // SAFETY: as above.
        let (ret, info) = unsafe {
            (
                FrameRet::from_value(header(base, RET_SLOT)),
                FrameInfo::from_value(header(base, INFO_SLOT)),
            )
        };
        let native_caller = match ret.kind() {
            FrameKind::Entry => true,
            FrameKind::Gen => info.flags() & INFO_NATIVE_RESUMER != 0,
            FrameKind::Py | FrameKind::Cont => false,
        };
        let generator = (ret.kind() == FrameKind::Gen)
            // SAFETY: slot 0 of a live `GEN` frame is its generator.
            .then(|| unsafe { base.read() })
            .filter(|value| AnyGen::downcast(*value).is_some());
        // SAFETY: as above.
        self.next = unsafe { caller_of(base) };
        // SAFETY: a frame's executing PC points into its function's code.
        let offset = unsafe { function.code().pc_of(pc) };
        Some(Frame {
            base,
            function,
            offset,
            native_caller,
            generator,
        })
    }
}

/// Appends one `FrameInfo` record: kind 1, the file name, the qualified name, the source
/// range and the opcode name. Oversized metadata leaves only the frame's names.
pub fn write_frame(
    out: &mut Writer,
    function: Gc<Function>,
    offset: u32,
    opname: Option<OpnameAt>,
) {
    let code = function.code();
    out.u8(1);
    out.text_limited(code.filename(), NAME_LIMIT);
    out.text_limited(code.qualname(), NAME_LIMIT);
    let degraded = code.linetable_may_exceed(MAX_LINETABLE_SIZE)
        && *out
            .oversized_linetables
            .entry(code.as_ptr().addr())
            .or_insert_with(|| code.linetable_exceeds(MAX_LINETABLE_SIZE));
    let coordinates = if degraded {
        [NO_FRAME_LOCATION, -1, -1, -1]
    } else {
        let location = code.location(offset);
        if location.line == 0 {
            [-1; 4]
        } else {
            [
                location.line,
                location.end_line,
                location.col,
                location.end_col,
            ]
            .map(|value| i32::try_from(value).unwrap_or(-1))
        }
    };
    for coordinate in coordinates {
        out.i32(coordinate);
    }
    match opname
        .filter(|_| !degraded)
        .and_then(|opname| opname(code, offset))
    {
        Some(name) => out.literal(name),
        None => out.u32(NO_STRING),
    }
}

/// Appends the `<native>` marker record (kind 0).
pub fn write_native(out: &mut Writer) {
    out.u8(0);
}

/// Appends the `<GC>` marker record (kind 2).
pub fn write_gc(out: &mut Writer) {
    out.u8(2);
}

/// Appends a frame list: its length, then [`write_frame`]/[`write_native`]/[`write_gc`]
/// records; fails past [`MAX_FRAME_CHAIN_DEPTH`] frames.
///
/// As CPython's frame walk: a `<GC>` record goes before the frame `gc_frame` names, and a
/// `<native>` record after a frame native code entered unless a `<GC>` record follows.
fn write_frames(
    out: &mut Writer,
    frames: impl Iterator<Item = Frame>,
    native: bool,
    gc_frame: Option<*mut Value>,
    opname: Option<OpnameAt>,
) -> Result<(), &'static str> {
    let count = out.placeholder();
    let mut records = 0;
    let mut pending_native = false;
    for (depth, frame) in frames.enumerate() {
        if depth >= MAX_FRAME_CHAIN_DEPTH {
            return Err("Too many stack frames (possible infinite loop)");
        }
        if gc_frame == Some(frame.base) {
            write_gc(out);
            records += 1;
        } else if pending_native {
            write_native(out);
            records += 1;
        }
        write_frame(out, frame.function, frame.offset, opname);
        records += 1;
        pending_native = native && frame.native_caller;
    }
    if pending_native {
        write_native(out);
        records += 1;
    }
    out.patch(count, records);
    Ok(())
}

/// Whether the OS runs `view`'s thread right now; `None` when that cannot be read.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn os_running(view: &ThreadView) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read(format!("/proc/self/task/{}/stat", view.native_id())).ok()?;
        // `tid (comm) S ...`: the name may hold parentheses, so the state follows the last.
        let close = stat.iter().rposition(|&byte| byte == b')')?;
        Some(stat.get(close + 2) == Some(&b'R'))
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_mach_thread_np(thread: usize) -> u32;
            fn thread_info(thread: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
        }
        /// `THREAD_BASIC_INFO`.
        const BASIC_INFO: u32 = 3;
        /// `TH_STATE_RUNNING`.
        const RUNNING: i32 = 1;
        /// The word of `thread_basic_info_data_t` that holds `run_state` (after two
        /// `time_value_t`s, `cpu_usage` and `policy`).
        const RUN_STATE: usize = 6;
        // `thread_basic_info_data_t`: ten 32-bit words.
        let mut info = [0_i32; 10];
        let mut count = info.len() as u32;
        // SAFETY: the ident is the `pthread_t` of a registered, hence running, OS thread;
        // `info` holds `count` writable words.
        let status = unsafe {
            let port = pthread_mach_thread_np(view.ident() as usize);
            thread_info(port, BASIC_INFO, info.as_mut_ptr(), &raw mut count)
        };
        (status == 0).then_some(info[RUN_STATE] == RUNNING)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn os_running(_: &ThreadView) -> Option<bool> {
    None
}

/// Appends `vm`'s `InterpreterInfo` record as `options` asks; false, with nothing written,
/// when `options.only_active_thread` finds no thread holding the GIL.
///
/// The record is the interpreter's id and threads (native id, status bits, frames); a thread
/// with too many frames fails it with CPython's message.
///
/// # Safety
/// The caller holds `vm`'s GIL as an inspector; `holder` is the state address
/// [`crate::gil::Gil::inspect`] reported.
pub unsafe fn write_interpreter(
    vm: &Interpreter,
    holder: usize,
    options: StackOptions,
    opname: OpnameAt,
    out: &mut Writer,
) -> Result<bool, &'static str> {
    // SAFETY: caller contract.
    let views = unsafe { threads(vm) };
    let selected: Vec<&ThreadView> = if options.only_active_thread {
        views
            .iter()
            .filter(|view| view.address() == holder)
            .collect()
    } else if options.all_threads {
        views.iter().collect()
    } else {
        views.iter().filter(|view| view.is_main()).collect()
    };
    if options.only_active_thread && selected.is_empty() {
        return Ok(false);
    }
    out.i64(interpreters::id_of_interpreter(vm));
    let count = out.placeholder();
    let mut written = 0;
    let opname = options.opcodes.then_some(opname);
    for view in selected {
        let mut status = 0;
        let holds = view.address() == holder;
        if holds {
            status |= STATUS_HAS_GIL;
        }
        if view.has_exception() {
            status |= STATUS_HAS_EXCEPTION;
        }
        if options.mode == MODE_CPU || options.mode == MODE_ALL {
            // The holder handed the GIL over at this request: it was running.
            let running = if holds { Some(true) } else { os_running(view) };
            match running {
                Some(true) => status |= STATUS_ON_CPU,
                Some(false) => {}
                None => status |= STATUS_UNKNOWN,
            }
        } else {
            status |= STATUS_UNKNOWN;
        }
        if view.is_main() {
            status |= STATUS_MAIN_THREAD;
        }
        let required = match options.mode {
            MODE_CPU => STATUS_ON_CPU,
            MODE_GIL => STATUS_HAS_GIL,
            MODE_EXCEPTION => STATUS_HAS_EXCEPTION,
            _ => 0,
        };
        if options.skip_non_matching_threads && required != 0 && status & required == 0 {
            continue;
        }
        out.u64(view.native_id());
        out.u32(status);
        let gc_frame = (options.gc && !vm.gc_frame().is_null()).then_some(vm.gc_frame());
        write_frames(out, view.frames(), options.native, gc_frame, opname)?;
        written += 1;
    }
    out.patch(count, written);
    Ok(true)
}

/// Where each running generator's `GEN` frame executes, by the generator's value bits: what
/// [`write_await_chain`] reports for a coroutine that runs.
pub type RunningFrames = HashMap<u64, (Gc<Function>, u32)>;

/// The running generators of every thread ([`RunningFrames`]).
pub fn running_frames(views: &[ThreadView]) -> RunningFrames {
    let mut running = HashMap::new();
    for view in views {
        for frame in view.frames() {
            if let Some(generator) = frame.generator {
                running.insert(generator.to_bits(), (frame.function, frame.offset));
            }
        }
    }
    running
}

/// The coroutine or async generator to walk for the awaitable `value`.
///
/// As CPython's `get_coro_like_address`: a coroutine itself, the async generator an
/// `async_generator_asend`/`athrow` awaitable steps; `None` for anything else.
pub fn coro_like(vm: &Interpreter, value: Value) -> Option<AnyGen> {
    if let Some(object) = AnyGen::downcast(value) {
        return (object.kind() == GenKind::Coroutine).then_some(object);
    }
    let target = crate::coro::adapter_target(vm, value)?;
    AnyGen::downcast(target).filter(|object| object.kind() == GenKind::AsyncGenerator)
}

/// Appends the frames of a coroutine's `await` chain, innermost first.
///
/// As CPython's `parse_coro_chain`: from `coro` through each suspended coroutine's `cr_await`
/// while it is coroutine-like ([`coro_like`]); a running coroutine is where its frame
/// executes, one not started is at its first instruction, a finished one ends the chain.
/// Fails past [`MAX_FRAME_CHAIN_DEPTH`] coroutines.
///
/// # Safety
/// The caller holds `vm`'s GIL as an inspector.
pub unsafe fn write_await_chain(
    vm: &Interpreter,
    out: &mut Writer,
    coro: Value,
    running: &RunningFrames,
    opname: Option<OpnameAt>,
) -> Result<(), &'static str> {
    let mut chain: Vec<(Gc<Function>, u32)> = Vec::new();
    let mut next = Some(coro);
    while let Some(value) = next.take() {
        if chain.len() >= MAX_FRAME_CHAIN_DEPTH {
            return Err("Too many coroutine frames (possible infinite loop)");
        }
        let Some(object) = coro_like(vm, value) else {
            break;
        };
        let value = object.value();
        let function = object.func();
        match object.state() {
            GenState::Finished => {}
            GenState::Created => chain.push((function, 0)),
            GenState::Running => chain.push(
                running
                    .get(&value.to_bits())
                    .copied()
                    .unwrap_or_else(|| (function, object.pc())),
            ),
            GenState::Suspended => {
                chain.push((function, object.yield_pc()));
                next = object.delegate();
            }
        }
    }
    out.u32(u32::try_from(chain.len()).unwrap_or(u32::MAX));
    for &(function, offset) in chain.iter().rev() {
        write_frame(out, function, offset, opname);
    }
    Ok(())
}

/// Appends the async stack of the task running `coro` on `view`'s thread.
///
/// That is the thread's frames from its innermost one out to the `GEN` frame of the
/// coroutine-like object `coro` stands for (included), as CPython's
/// `parse_async_frame_chain`; all of them when it is not on the thread's stack. Fails past
/// [`MAX_FRAME_CHAIN_DEPTH`] frames.
pub fn write_frames_until(
    vm: &Interpreter,
    out: &mut Writer,
    view: &ThreadView,
    coro: Value,
    opname: Option<OpnameAt>,
) -> Result<(), &'static str> {
    let target = coro_like(vm, coro).map(AnyGen::value);
    let count = out.placeholder();
    let mut records = 0;
    for frame in view.frames() {
        if records as usize >= MAX_FRAME_CHAIN_DEPTH {
            return Err("Too many async stack frames (possible infinite loop)");
        }
        write_frame(out, frame.function, frame.offset, opname);
        records += 1;
        if frame.generator.is_some() && frame.generator == target {
            break;
        }
    }
    out.patch(count, records);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// `sys.remote_exec` mailbox
// ---------------------------------------------------------------------------------------

/// The script path `sys.remote_exec` sent last, not yet taken by the main thread.
static SCRIPT: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// Whether [`SCRIPT`] holds a path: read on the main thread's polls without the mutex.
static SCRIPT_PENDING: AtomicBool = AtomicBool::new(false);

/// Stores `path` for the main thread of the interpreter whose poll word is `poll`.
///
/// That thread runs it at its next eval-breaker check ([`Thread::POLL_REMOTE`],
/// `VmThread::service_eval_breaker`), as CPython's `_PyRunRemoteDebugger`: a blocking call
/// it is in is not interrupted. A later path replaces one not run yet. Callable from any
/// thread, without the GIL.
pub fn post_script(path: Vec<u8>, poll: &AtomicU32) {
    *SCRIPT.lock().unwrap_or_else(PoisonError::into_inner) = Some(path);
    SCRIPT_PENDING.store(true, Ordering::Release);
    poll.fetch_or(Thread::POLL_REMOTE, Ordering::Release);
}

/// Whether a script waits for the main thread ([`post_script`]).
pub fn script_pending() -> bool {
    SCRIPT_PENDING.load(Ordering::Acquire)
}

/// Runs the script [`post_script`] stored, on the main interpreter's main thread.
///
/// As CPython's `_PyRunRemoteDebugger`: audit event `cpython.remote_debugger_script`,
/// `io.open_code`, `read()`, `close()`, then `exec(source, ns, ns)` with a fresh dict. Every
/// failure goes to `sys.unraisablehook` with CPython's message; nothing stays pending.
pub fn run_pending_script(vm: &mut VmThread) {
    // The caller cleared `POLL_REMOTE`, a read of the release `fetch_or` in `post_script`:
    // this fence makes the path stored before it visible.
    fence(Ordering::Acquire);
    if !script_pending() || !interpreters::is_main(vm) {
        return;
    }
    SCRIPT_PENDING.store(false, Ordering::Release);
    let Some(path) = SCRIPT.lock().unwrap_or_else(PoisonError::into_inner).take() else {
        return;
    };
    let decoded = intern::intern_static(&mut vm.rt, "surrogateescape")
        .and_then(|errors| bytes::decode(&mut vm.rt, &path, Value::MISSING, errors));
    let Ok(path) = decoded else {
        traceback::write_unraisable_message(vm, Value::NONE, "Can't decode debugger script");
        return;
    };
    let shown = Gc::<Str>::downcast(path).map_or_else(String::new, |text| format!("{}", *text));
    if vm.audit("cpython.remote_debugger_script", &[path]).is_err() {
        let message = format!("Audit hook failed for remote debugger script {shown}");
        traceback::write_unraisable_message(vm, Value::NONE, &message);
        return;
    }
    let Ok(file) = open_code(vm, path) else {
        let message = format!("Can't open debugger script {shown}");
        traceback::write_unraisable_message(vm, Value::NONE, &message);
        return;
    };
    let source = call_method(vm, file, "read", &[]);
    if source.is_err() {
        let message = format!("Error reading debugger script {shown}");
        traceback::write_unraisable_message(vm, Value::NONE, &message);
    }
    if call_method(vm, file, "close", &[]).is_err() {
        let message = format!("Error closing debugger script {shown}");
        traceback::write_unraisable_message(vm, Value::NONE, &message);
    }
    if let Ok(source) = source
        && run_source(vm, source).is_err()
    {
        let message = format!("Error executing debugger script {shown}");
        traceback::write_unraisable_message(vm, Value::NONE, &message);
    }
}

/// `io.open_code(path)`.
fn open_code(vm: &mut VmThread, path: Value) -> objects::PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "io")?;
    let level = Value::int(0).expect("zero");
    let io = import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let name = intern::intern_static(&mut vm.rt, "open_code")?;
    let function = attribute::getattr(&mut vm.rt, io, name)?;
    call::call_value(vm, function, &[path], Value::NONE)
}

/// `object.name(*args)`.
fn call_method(
    vm: &mut VmThread,
    object: Value,
    name: &'static str,
    args: &[Value],
) -> objects::PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, name)?;
    let method = attribute::getattr(&mut vm.rt, object, name)?;
    call::call_value(vm, method, args, Value::NONE)
}

/// `exec(source, ns, ns)` with a fresh dict, as `PyRun_String(source, Py_file_input, ns, ns)`.
fn run_source(vm: &mut VmThread, source: Value) -> objects::PyResult<Value> {
    let namespace = dict::new(&mut vm.rt)?;
    let name = intern::intern_static(&mut vm.rt, "exec")?;
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins());
    let exec = match builtins {
        Some(builtins) => dict::lookup(&mut vm.rt, builtins, name)?,
        None => None,
    };
    let Some(exec) = exec else {
        return Err(vm
            .rt
            .raise(objects::Exc::RuntimeError, "builtins.exec is missing"));
    };
    call::call_value(vm, exec, &[source, namespace, namespace], Value::NONE)
}
