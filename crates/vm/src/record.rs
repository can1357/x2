//! The trace recorder (PLAN.md §2.10 item 8, Phase 9; docs/contracts/jit.md §5).
//!
//! Under `--record`, the first trip of a loop's hot counter installs the recording dispatch state
//! for this thread (`dispatch::RECORDING`, or the `match` driver's record mode), which logs
//! every executed instruction from the loop header until the loop closes back on its header
//! or the recording aborts, then restores the normal state (D6: no flag checks in the normal
//! handlers).
//!
//! Each instruction is logged from the **canonical** bytecode (`Code::canon`): its opcode and
//! operands, the quickened form in place in the execution copy and its inline-cache state,
//! the observed types of the registers it reads and writes, the guards a trace compiler
//! would emit for it, and, when it has guards, the snapshot an exit there restores. The
//! recording runs the generic variant of every handler, so it observes exactly what the
//! interpreter does and changes nothing (quickening proceeds as usual).
//!
//! Termination, after LuaJIT's trace recorder: the loop closes when control reaches the
//! header again in the loop's frame; it aborts on an exception, when control leaves the
//! loop body `[header, latch]` in the loop's frame, on a backward jump to another header
//! (an inner loop, or a loop in a called function), above [`MAX_DEPTH`] nested Python calls,
//! after [`MAX_INSTRUCTIONS`] instructions, when Python code runs under a nested driver
//! (native code in between), when the loop's frame returns or yields, and when tracing
//! starts. Every loop (code object and header) is recorded at most once per thread.
//!
//! Nothing here allocates on the heap or runs Python: the recorder reads values, type names
//! and versions, and writes Rust strings, so recording never changes GC timing.

use core::fmt::Write as _;
use core::ptr;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};

use abi::{
    Access, CALLER_BASE_SLOT, CallerBase, Ctl, FUNC_SLOT, FrameRet, Ins, Kind, Op, Operands,
    RET_SLOT, Role, SiteKind, Span, St, Value, Wide,
};
use compiler::NameIdx;
use objects::{Gc, Rt};

use crate::code::{Code, running_code};
use crate::frame::header;
use crate::function::Function;
use crate::quicken::core_word;
use crate::state::{Record, VmThread};

/// Instructions after which a recording aborts (`trace too long`).
pub const MAX_INSTRUCTIONS: u32 = 1000;
/// Nested Python calls below the loop's frame after which a recording aborts
/// (`call depth`).
pub const MAX_DEPTH: u32 = 3;

/// The first line of every recorder output.
pub const FORMAT_LINE: &str = "# x2 trace recording v1";

/// Where the recorder writes.
#[derive(Debug)]
enum Sink {
    /// Standard error.
    Stderr,
    /// The `--record=FILE` file, once opened.
    File(Option<File>),
    /// Memory, for tests.
    Buffer(String),
}

/// The per-thread recorder: its output, the loops recorded so far and the active recording.
#[derive(Debug)]
pub struct Recorder {
    /// Output.
    sink: Sink,
    /// True once [`FORMAT_LINE`] was written.
    started: bool,
    /// `(code address, header offset)` of every loop recorded so far; `u32::MAX` as the
    /// offset marks a function noted hot.
    recorded: BTreeSet<(usize, u32)>,
    /// Recordings started so far (trace numbers count from 1).
    traces: u32,
    /// The recording in progress.
    trace: Option<Box<Trace>>,
}

impl Recorder {
    /// A recorder writing where `record` says (nothing for [`Record::Off`]).
    pub const fn new(record: Record) -> Self {
        Self {
            sink: match record {
                Record::File => Sink::File(None),
                Record::Buffer => Sink::Buffer(String::new()),
                Record::Off | Record::Stderr => Sink::Stderr,
            },
            started: false,
            recorded: BTreeSet::new(),
            traces: 0,
            trace: None,
        }
    }

    /// True while a loop is being recorded.
    pub const fn active(&self) -> bool {
        self.trace.is_some()
    }

    /// Creates (truncates) the `--record=FILE` output.
    pub(crate) fn open_file(&mut self, path: &str) -> io::Result<()> {
        self.sink = Sink::File(Some(File::create(path)?));
        self.started = false;
        Ok(())
    }

    /// The buffered output, emptied (empty unless the sink is the buffer).
    pub(crate) fn take_buffer(&mut self) -> String {
        match &mut self.sink {
            Sink::Buffer(text) => core::mem::take(text),
            Sink::Stderr | Sink::File(_) => String::new(),
        }
    }

    /// Writes `text` (whole lines), preceded by [`FORMAT_LINE`] the first time. Write errors
    /// are ignored: recording is a diagnostic and never changes the program's behaviour.
    fn emit(&mut self, text: &str) {
        let mut out = String::new();
        if !self.started {
            self.started = true;
            out.push_str(FORMAT_LINE);
            out.push('\n');
        }
        out.push_str(text);
        match &mut self.sink {
            Sink::Stderr => {
                let _ = io::stderr().write_all(out.as_bytes());
            }
            Sink::File(Some(file)) => {
                let _ = file.write_all(out.as_bytes());
            }
            Sink::File(None) => {}
            Sink::Buffer(buffer) => buffer.push_str(&out),
        }
    }
}

/// One recording in progress.
#[derive(Debug)]
struct Trace {
    /// Trace number.
    number: u32,
    /// Word offset of the loop header.
    header: u32,
    /// Word offset of the back edge that tripped the counter.
    latch: u32,
    /// The loop's frame.
    base: *mut Value,
    /// `th.depth` of the loop's frame.
    depth: u32,
    /// The driver floor the loop runs under (a nested driver has another).
    native_sp: *const u8,
    /// The text so far.
    text: String,
    /// Instructions recorded.
    instructions: u32,
    /// Guards emitted.
    guards: u32,
    /// Instructions with at least one guard (potential exits).
    exits: u32,
    /// Frame and word offset of the previous instruction.
    last: (*mut Value, u32),
    /// Known types: slot address → type label, for slots whose type the trace established
    /// (a guard, or an operation whose result type follows from its operand types).
    known: BTreeMap<usize, String>,
    /// The instruction between [`before`] and [`after`].
    pending: Option<Pending>,
}

/// What [`before`] learned about the running instruction for [`after`].
#[derive(Debug)]
struct Pending {
    /// Its frame.
    base: *mut Value,
    /// Its canonical opcode.
    op: Op,
    /// Word offset of the next instruction in sequence.
    fallthrough: u32,
    /// Word offset of its jump target, for conditional branches.
    target: Option<u32>,
    /// Registers it writes as single slots (`Reg` roles).
    writes: Vec<usize>,
    /// Registers it writes through windows (types unknown afterwards).
    window_writes: Vec<usize>,
    /// Labels of its guarded reads.
    inputs: Vec<String>,
    /// For `MOVE`: the source register.
    move_source: Option<usize>,
    /// The instruction's lines so far.
    text: String,
    /// Guards so far.
    guards: Vec<String>,
    /// The snapshot an exit at this instruction restores.
    snapshot: String,
}

/// An instruction decoded from the canonical words.
struct Decoded {
    /// The canonical opcode.
    op: Op,
    /// The form in place in the execution copy.
    form: Op,
    /// Roles and values of the core fields (A, B, C or A, D), D sign-extended when signed.
    fields: Vec<(Role, i64)>,
    /// Role and payload of the X word.
    x: Option<(Role, Ins)>,
    /// Words of the instruction, prefix and X word included.
    words: u32,
}

/// Decodes the instruction at word offset `offset` of `code`.
fn decode(code: &Code, offset: u32) -> Option<Decoded> {
    let canon = code.canon();
    let at = offset as usize;
    let first = *canon.get(at)?;
    let (core, wide, prefix) = if first.op() == Some(Op::WIDE) {
        let core = *canon.get(at + 1)?;
        (core, Some(Wide::new(first, core)), 1)
    } else {
        (first, None, 0)
    };
    let op = core.op()?;
    let field = |name: u8, signed: bool| -> i64 {
        match (wide, name) {
            (Some(w), b'a') => w.a() as i64,
            (Some(w), b'b') => w.b() as i64,
            (Some(w), b'c') => w.c() as i64,
            (Some(w), _) if signed => w.sd() as i64,
            (Some(w), _) => w.d() as i64,
            (None, b'a') => core.a() as i64,
            (None, b'b') => core.b() as i64,
            (None, b'c') => core.c() as i64,
            (None, _) if signed => core.sd() as i64,
            (None, _) => core.d() as i64,
        }
    };
    let info = op.info();
    let fields = match op.operands_for_c(field(b'c', false) as u32) {
        Operands::Abc { a, b, c } => vec![
            (a, field(b'a', false)),
            (b, field(b'b', false)),
            (c, field(b'c', false)),
        ],
        Operands::Ad { a, d } => vec![(a, field(b'a', false)), (d, field(b'd', d.is_signed()))],
    };
    let x_at = at + prefix + 1;
    let x = match info.x {
        Some(role) => Some((role, *canon.get(x_at)?)),
        None => None,
    };
    // SAFETY: `offset` is an instruction start of `code`'s execution copy.
    let form = unsafe { (*core_word(code.at(offset))).op() }.unwrap_or(op);
    Some(Decoded {
        op,
        form,
        fields,
        x,
        words: (prefix + 1 + op.x_words()) as u32,
    })
}

/// The frame slots of a register window starting at `start`: `count` is the instruction's
/// `Count` field, `extra` its `Count` X word (`UNPACK_EX`).
fn window(span: Span, start: usize, count: usize, extra: usize) -> Vec<usize> {
    let callee = start.wrapping_sub(2);
    match span {
        Span::Fixed(len) => (start..start + usize::from(len)).collect(),
        Span::Count => (start..start + count).collect(),
        Span::Pairs => (start..start + 2 * count).collect(),
        Span::UnpackEx => (start..start + count + 1 + extra).collect(),
        Span::Call => core::iter::once(callee)
            .chain(start..start + count)
            .collect(),
        Span::CallMethod => core::iter::once(callee)
            .chain(start..=(start + count))
            .collect(),
        Span::CallEx => vec![callee],
    }
}

/// True for read operands a trace compiler passes through without a type guard (values
/// stored, returned, yielded, compared by identity).
const fn passes_through(op: Op, field: usize) -> bool {
    matches!(
        (op, field),
        (Op::MOVE | Op::STORE_CELL | Op::LIST_APPEND | Op::SET_ADD, 1)
            | (
                Op::STORE_GLOBAL
                    | Op::STORE_NAME
                    | Op::STORE_ATTR
                    | Op::SET_ITEM
                    | Op::SET_ITEM_K
                    | Op::RETURN
                    | Op::YIELD,
                0
            )
            | (Op::DICT_SET, 2)
            | (Op::CMP_IS | Op::CMP_IS_NOT, 1 | 2)
    )
}

/// True for the arithmetic opcodes (VV, VK, KV, in-place VV and VK) and the unary numeric
/// ones, whose result type follows from numeric operand types.
const fn is_numeric(op: Op) -> bool {
    let byte = op as u8;
    matches!(byte, 0x70..=0xbc) && byte & 0x0f <= 0x0c
        || matches!(
            op,
            Op::POS
                | Op::NEG
                | Op::INVERT
                | Op::CMP_EQ
                | Op::CMP_NE
                | Op::CMP_LT
                | Op::CMP_LE
                | Op::CMP_GT
                | Op::CMP_GE
                | Op::BOOL
        )
}

/// The arithmetic operator of a binary arithmetic opcode (`ADD` = 0 … `OR` = 12).
const fn arith_operator(op: Op) -> Option<u8> {
    let byte = op as u8;
    if matches!(byte, 0x70..=0xbc) && byte & 0x0f <= 0x0c {
        Some(byte & 0x0f)
    } else {
        None
    }
}

/// The type label of a value: the tag for immediates and exact kinds, the type's name and
/// version for other heap objects.
fn label(rt: &Rt, value: Value) -> String {
    match value.kind() {
        Kind::Float => "float".into(),
        Kind::Int => "int".into(),
        Kind::Bool => "bool".into(),
        Kind::None => "None".into(),
        Kind::Special if value.is_unbound() => "unbound".into(),
        Kind::Special if value.is_no_self() => "noself".into(),
        Kind::Special if value.is_ellipsis() => "ellipsis".into(),
        Kind::Special if value.is_undefined() => "undefined".into(),
        Kind::Special if value.is_not_implemented() => "notimplemented".into(),
        Kind::Special => "special".into(),
        Kind::Str => "str".into(),
        Kind::List => "list".into(),
        Kind::Dict => "dict".into(),
        Kind::Tuple => "tuple".into(),
        Kind::BigInt => "bigint".into(),
        Kind::Func => "function".into(),
        Kind::Obj => format!(
            "{}@v{}",
            rt.type_name(value),
            rt.type_of(value).version.get()
        ),
    }
}

/// A constant for the operand list: immediates and strings by value, others by type.
fn constant_text(rt: &Rt, value: Value) -> String {
    match value.kind() {
        Kind::Int => value.as_int().to_string(),
        Kind::Float => format!("{:?}", value.as_f64()),
        Kind::Bool => String::from(if value.as_bool() { "True" } else { "False" }),
        Kind::None => "None".into(),
        Kind::Str => Gc::<objects::string::Str>::downcast(value)
            .map_or_else(|| "str".into(), |text| format!("'{}'", *text)),
        _ => format!("<{}>", label(rt, value)),
    }
}

/// `name@line` of a code object, as frame markers and headers print it.
fn code_name(code: &Code) -> String {
    let text = |value: Value| {
        Gc::<objects::string::Str>::downcast(value)
            .map_or_else(|| "?".to_owned(), |text| text.to_string())
    };
    format!(
        "{} ({}:{})",
        text(code.qualname()),
        text(code.filename()),
        code.first_line()
    )
}

/// The site record text of an instruction and the guard its quickened form implies.
fn site_text(code: &Code, kind: SiteKind, index: usize, form: Op) -> (String, Option<String>) {
    let quickened = form.is_quickened();
    let name = |value: Value| {
        Gc::<objects::string::Str>::downcast(value)
            .map_or_else(String::new, |text| format!(" '{}'", *text))
    };
    let state = if quickened {
        form.name().to_owned()
    } else {
        "generic".to_owned()
    };
    match kind {
        SiteKind::Attr => {
            let Some(site) = code.attr_sites().get(index) else {
                return (format!("attr#{index}"), None);
            };
            let guard = quickened.then(|| {
                let mut guard = format!("site attr#{index} type_version={}", site.type_version);
                if site.aux_version != 0 {
                    let _ = write!(guard, " aux_version={}", site.aux_version);
                }
                guard
            });
            (format!("attr#{index}{} {state}", name(site.name)), guard)
        }
        SiteKind::Global => {
            let Some(site) = code.global_sites().get(index) else {
                return (format!("global#{index}"), None);
            };
            let guard = quickened.then(|| {
                let mut guard = format!(
                    "site global#{index} globals keys_version={}",
                    site.globals_version
                );
                if site.builtins_version != 0 {
                    let _ = write!(guard, " builtins keys_version={}", site.builtins_version);
                }
                guard
            });
            (format!("global#{index}{} {state}", name(site.name)), guard)
        }
        SiteKind::Call => {
            let Some(site) = code.call_sites().get(index) else {
                return (format!("call#{index}"), None);
            };
            let guard = quickened.then(|| {
                let mut guard = format!("site call#{index} callee version={}", site.version);
                if site.class_version != 0 {
                    let _ = write!(guard, " class version={}", site.class_version);
                }
                guard
            });
            (format!("call#{index} {state}"), guard)
        }
        SiteKind::Item => (
            format!("item#{index} {state}"),
            quickened.then(|| format!("site item#{index} form {state}")),
        ),
        SiteKind::Iter => (
            format!("iter#{index} {state}"),
            quickened.then(|| format!("site iter#{index} form {state}")),
        ),
    }
}

/// The label of a site kind, as operands print it.
const fn site_label(kind: SiteKind) -> &'static str {
    match kind {
        SiteKind::Attr => "attr",
        SiteKind::Global => "global",
        SiteKind::Call => "call",
        SiteKind::Item => "item",
        SiteKind::Iter => "iter",
    }
}

/// `rN` or `rN-rM` for a run of registers (`-` when empty).
fn registers(slots: &[usize]) -> String {
    match (slots.first(), slots.last()) {
        (Some(first), Some(last)) if first == last => format!("r{first}"),
        (Some(first), Some(last)) => format!("r{first}-r{last}"),
        _ => "-".to_owned(),
    }
}

/// The snapshot an exit at word offset `offset` of `code`, in the frame at `base`, restores:
/// that frame's live registers, then each caller's up to the loop's frame at `loop_base`,
/// with the PC it resumes at.
///
/// # Safety
/// `base` is a live frame running `code`, reached from the loop's frame by Python calls.
unsafe fn snapshot(code: &Code, offset: u32, base: *mut Value, loop_base: *mut Value) -> String {
    let live = |top: usize| registers(&(0..top).collect::<Vec<_>>());
    let mut text = format!("snapshot pc {offset} {}", live(code.live_top(offset)));
    let mut frame = base;
    for _ in 0..=MAX_DEPTH {
        if frame == loop_base {
            break;
        }
        // SAFETY: a live frame has a complete header naming its caller (caller contract).
        let (caller, ret) = unsafe {
            (
                CallerBase::from_value(header(frame, CALLER_BASE_SLOT)).base(),
                FrameRet::from_value(header(frame, RET_SLOT)).pc(),
            )
        };
        // SAFETY: as above.
        let Some(function) = Gc::<Function>::exact(unsafe { header(caller, FUNC_SLOT) }) else {
            break;
        };
        let caller_code = function.code();
        let Some(top) = caller_code.live_top_at(ret) else {
            break;
        };
        // SAFETY: `live_top_at` found `ret` inside the caller's execution copy.
        let resume = unsafe { caller_code.pc_of(ret) };
        let _ = write!(text, " | ret pc {resume} {}", live(top));
        frame = caller;
    }
    text
}

/// Notes the function-entry trip of `code` in the recording (once per code object).
pub(crate) fn note_hot_function(vm: &mut VmThread, code: Gc<Code>) {
    let Some(recorder) = vm.shared_mut().hot.recorder.as_deref_mut() else {
        return;
    };
    let key = (ptr::from_ref::<Code>(&*code).addr(), u32::MAX);
    if recorder.recorded.insert(key) {
        recorder.emit(&format!("hot function {}\n", code_name(&code)));
    }
}

/// Starts recording the loop whose header `header` the back edge at `latch` just reached in
/// the frame at `base` running `code`, unless a recording is active or this loop was
/// recorded before; installs the recording dispatch state.
pub(crate) fn start(
    vm: &mut VmThread,
    code: Gc<Code>,
    header: *const Ins,
    latch: *const Ins,
    base: *mut Value,
) {
    let native_sp = vm.driver_native_sp();
    let depth = vm.rt.th.depth;
    let Some(recorder) = vm.shared_mut().hot.recorder.as_deref_mut() else {
        return;
    };
    if recorder.trace.is_some() {
        return;
    }
    // SAFETY: both PCs belong to the running frame's code (the back edge and its target).
    let (header, latch) = unsafe { (code.pc_of(header), code.pc_of(latch)) };
    let address = ptr::from_ref::<Code>(&*code).addr();
    if !recorder.recorded.insert((address, header)) {
        return;
    }
    recorder.traces += 1;
    let number = recorder.traces;
    let text = format!(
        "trace {number} start {} loop pc {header}-{latch} line {}\n",
        code_name(&code),
        code.location(header).line
    );
    recorder.trace = Some(Box::new(Trace {
        number,
        header,
        latch,
        base,
        depth,
        native_sp,
        text,
        instructions: 0,
        guards: 0,
        exits: 0,
        last: (ptr::null_mut(), 0),
        known: BTreeMap::new(),
        pending: None,
    }));
    vm.refresh_dispatch();
}

/// Ends the active recording, if any: `reason` is `loop closed` for a completed trace, else
/// the abort reason. Writes the trace and restores the normal dispatch state.
pub(crate) fn finish(vm: &mut VmThread, closed: bool, reason: &str) {
    let Some(recorder) = vm.shared_mut().hot.recorder.as_deref_mut() else {
        return;
    };
    let Some(mut trace) = recorder.trace.take() else {
        return;
    };
    if let Some(pending) = trace.pending.take() {
        trace.text.push_str(&pending.text);
    }
    let _ = writeln!(
        trace.text,
        "trace {} {} {reason}: {} instructions, {} guards, {} exits\n",
        trace.number,
        if closed { "end" } else { "abort" },
        trace.instructions,
        trace.guards,
        trace.exits
    );
    recorder.emit(&trace.text);
    vm.refresh_dispatch();
}

/// Aborts the active recording with `reason` (tracing started); nothing when none is active.
pub(crate) fn abort(vm: &mut VmThread, reason: &str) {
    finish(vm, false, reason);
}

/// What the recording dispatch state (`dispatch::RECORDING`, the `match` driver's record
/// mode) reports every executed instruction to.
///
/// The text recorder of `--record` is one implementation ([`TextSink`]); a JIT engine's IR
/// recorder is the other ([`crate::jit_api::JitEngine::record_sink`]). The text recorder
/// takes precedence while it records.
pub trait RecordSink {
    /// The step before the instruction whose core word was just fetched into `st` (`st.pc`
    /// past it). False when the sink records no more (the recording ended here or
    /// elsewhere): the caller runs the instruction with the normal dispatch state. True after
    /// recording it: the caller runs its generic variant, then calls [`RecordSink::after`].
    ///
    /// # Safety
    /// `st` is a running handler's state at the start of an instruction (core word fetched).
    unsafe fn before(&self, st: &St) -> bool;

    /// The step after the instruction [`RecordSink::before`] recorded ran with outcome `ctl`
    /// (before the unwinder).
    ///
    /// # Safety
    /// `st` is the state the instruction's body left.
    unsafe fn after(&self, st: &St, ctl: Ctl);

    /// True when the next nested activation (native code the recorded instruction runs
    /// calling back into Python) is recorded too instead of suspending the recording: the
    /// JIT recorder following a native consumer's generator body.
    fn follows_nested(&self) -> bool {
        false
    }
}

/// The `--record` text recorder as a [`RecordSink`].
#[derive(Clone, Copy, Debug)]
pub struct TextSink;

impl RecordSink for TextSink {
    unsafe fn before(&self, st: &St) -> bool {
        // SAFETY: caller contract.
        unsafe { text_before(st) }
    }

    unsafe fn after(&self, st: &St, ctl: Ctl) {
        // SAFETY: caller contract.
        unsafe { text_after(st, ctl) }
    }
}

/// The sink recording on the thread of `st`: the text recorder while it records, else the JIT
/// engine's recorder, if any.
///
/// # Safety
/// `st.th` is the running thread.
unsafe fn active_sink<'a>(st: &St) -> Option<&'a dyn RecordSink> {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(st.th) };
    if vm.interpreter().hot.recording() {
        return Some(&TextSink);
    }
    // SAFETY: caller contract.
    unsafe { crate::jit_api::engine(st.th) }?.record_sink()
}

/// Whether a sink records: the text recorder while it records, else the JIT engine's
/// recorder while it has a recording.
///
/// # Safety
/// `st.th` is the running thread.
pub unsafe fn recording(st: &St) -> bool {
    // SAFETY: caller contract.
    unsafe { active_sink(st) }.is_some()
}

/// The recording dispatch state's step before an instruction: [`RecordSink::before`] of the
/// active sink; false when none records.
///
/// # Safety
/// As [`RecordSink::before`].
pub unsafe fn before(st: &St) -> bool {
    // SAFETY: caller contract.
    unsafe { active_sink(st) }.is_some_and(|sink| {
        // SAFETY: caller contract.
        unsafe { sink.before(st) }
    })
}

/// Run the recorder-selected guest implementation of a native method, with
/// the receiver and arguments already in the call window. Inside a callback,
/// deoptimization resumes in this real frame; it never replays the callback.
///
/// # Safety
/// The pre-step recorded this instruction; `o` addresses its live call window.
#[inline]
pub(crate) unsafe fn enter_recorded_method(st: &mut St, o: impl crate::operand::Operands) -> Option<Ctl> {
    // SAFETY: `st` belongs to the running thread.
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    let (start, body) = vm.jit_local.recorded_method.take()?;
    if start != st.pc.wrapping_sub(1).addr() { return None; }
    // SAFETY: the recorder requested a narrow CALL_METHOD at precisely this
    // address. The X word precedes the callee's return address.
    unsafe {
        st.fetch();
        Some(crate::frame::enter_py(st, o, o.a(), o.b(), o.c() + 1, body))
    }
}

/// The recording dispatch state's step after an instruction: [`RecordSink::after`] of the
/// active sink.
///
/// # Safety
/// As [`RecordSink::after`].
pub unsafe fn after(st: &St, ctl: Ctl) {
    // SAFETY: caller contract.
    if let Some(sink) = unsafe { active_sink(st) } {
        // SAFETY: caller contract.
        unsafe { sink.after(st, ctl) };
    }
}

/// The text recorder's step before the instruction whose core word was just fetched into
/// `st` ([`RecordSink::before`]).
///
/// `st.pc` is past the core word. Returns false when no recording is active any more (the
/// loop closed here, or it ended elsewhere): the caller runs the instruction with the normal
/// dispatch state. Returns true after logging it: the caller runs its generic variant, then
/// calls [`text_after`].
///
/// # Safety
/// `st` is a running handler's state at the start of an instruction (core word fetched).
unsafe fn text_before(st: &St) -> bool {
    // SAFETY: drivers pass the running thread; nothing else borrows its state here.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let native_sp = vm.driver_native_sp();
    let th_depth = vm.rt.th.depth;
    let Some(trace) = vm
        .shared
        .get_mut()
        .hot
        .recorder
        .as_deref_mut()
        .and_then(|recorder| recorder.trace.as_deref_mut())
    else {
        return false;
    };
    if st.ins.op_byte() == crate::code::LAZY_ENTRY {
        // The entry of code that has not run yet: materialised by the body, then its `ENTER`
        // runs (and is logged) as the next instruction.
        return true;
    }
    // SAFETY: `st.kbase` is the running frame's.
    let code = unsafe { running_code(st) };
    let start = st.pc.wrapping_sub(1);
    // SAFETY: `start` is the instruction's first word in this code's execution copy.
    let offset = unsafe { code.pc_of(start) };
    let in_loop_frame = st.base == trace.base;
    let depth = th_depth.wrapping_sub(trace.depth);
    let abort = if native_sp != trace.native_sp {
        Some("nested driver")
    } else if in_loop_frame && offset == trace.header && trace.instructions > 0 {
        finish(vm, true, "loop closed");
        return false;
    } else if in_loop_frame && !(trace.header..=trace.latch).contains(&offset) {
        Some("left the loop")
    } else if trace.last.0 == st.base && offset <= trace.last.1 {
        Some("inner loop")
    } else if depth > MAX_DEPTH {
        Some("call depth")
    } else if trace.instructions >= MAX_INSTRUCTIONS {
        Some("trace too long")
    } else {
        None
    };
    if let Some(reason) = abort {
        finish(vm, false, reason);
        return false;
    }
    let Some(decoded) = decode(&code, offset) else {
        finish(vm, false, "undecodable instruction");
        return false;
    };
    let rt = &vm.rt;
    let Some(trace) = vm
        .shared
        .get_mut()
        .hot
        .recorder
        .as_deref_mut()
        .and_then(|recorder| recorder.trace.as_deref_mut())
    else {
        return false;
    };
    let mut pending = Pending {
        base: st.base,
        op: decoded.op,
        fallthrough: offset + decoded.words,
        target: None,
        writes: Vec::new(),
        window_writes: Vec::new(),
        inputs: Vec::new(),
        move_source: None,
        text: String::new(),
        guards: Vec::new(),
        // SAFETY: the frame at `st.base` is live and runs `code`, called from the loop's.
        snapshot: unsafe { snapshot(&code, offset, st.base, trace.base) },
    };
    if trace.last.0 != st.base {
        let _ = writeln!(pending.text, "  -- d{depth} {}", code_name(&code));
    }
    trace.last = (st.base, offset);
    let count = decoded
        .fields
        .iter()
        .find(|(role, _)| *role == Role::Count)
        .map_or(0, |&(_, value)| value as usize);
    let extra = match decoded.x {
        Some((Role::Count, word)) => word.bits() as usize,
        _ => 0,
    };
    let slot_label = |register: usize| {
        // SAFETY: verified operands name slots of the running frame.
        label(rt, unsafe { *st.base.add(register) })
    };
    let mut operands = Vec::new();
    let mut reads: Vec<(usize, bool)> = Vec::new();
    let mut sites = Vec::new();
    let fields = decoded
        .fields
        .iter()
        .map(|&(role, value)| (role, value, false))
        .chain(
            decoded
                .x
                .map(|(role, word)| (role, i64::from(word.bits()), true)),
        );
    for (index, (role, value, is_x)) in fields.enumerate() {
        let register = value as usize;
        match role {
            Role::Unused | Role::High => {}
            Role::Reg(access) => {
                operands.push(format!("r{register}"));
                if access != Access::Write {
                    reads.push((register, !passes_through(decoded.op, index)));
                }
                if access != Access::Read {
                    pending.writes.push(register);
                }
            }
            Role::Window(access, span) => {
                let slots = window(span, register, count, extra);
                operands.push(match span {
                    Span::Call | Span::CallMethod | Span::CallEx => {
                        format!("{}(call r{register})", registers(&slots))
                    }
                    _ => registers(&slots),
                });
                let calls = matches!(span, Span::Call | Span::CallMethod | Span::CallEx);
                if access != Access::Write {
                    for (position, &slot) in slots.iter().enumerate() {
                        reads.push((slot, calls && position == 0));
                    }
                }
                if access != Access::Read {
                    pending.window_writes.extend(slots);
                }
            }
            Role::Const => {
                let text = code
                    .consts()
                    .get(register)
                    .map_or_else(|| "?".to_owned(), |&value| constant_text(rt, value));
                operands.push(format!("K[{register}]={text}"));
            }
            Role::Name => {
                let name = code.name_at(NameIdx::new(value as u32));
                let text = Gc::<objects::string::Str>::downcast(name)
                    .map_or_else(String::new, |text| text.to_string());
                operands.push(format!("'{text}'"));
            }
            Role::Cell => operands.push(format!("cell{register}")),
            Role::Site(kind) => {
                operands.push(format!("{}#{register}", site_label(kind)));
                sites.push(site_text(&code, kind, register, decoded.form));
            }
            Role::Imm | Role::Count | Role::Flags => operands.push(value.to_string()),
            Role::Jump => {
                let displacement = if is_x {
                    Ins::from_bits(value as u32).x_displacement() as i64
                } else {
                    value
                };
                let target = (i64::from(pending.fallthrough) + displacement) as u32;
                operands.push(format!("->{target}"));
                if decoded.op != Op::JMP {
                    pending.target = Some(target);
                }
            }
        }
    }
    if decoded.op == Op::MOVE {
        pending.move_source = reads.first().map(|&(slot, _)| slot);
    }
    let _ = write!(
        pending.text,
        "  {:04} d{depth} pc {offset} {}",
        trace.instructions,
        decoded.op.name(),
    );
    if !operands.is_empty() {
        let _ = write!(pending.text, " {}", operands.join(", "));
    }
    if decoded.form != decoded.op {
        let _ = write!(pending.text, " [{}]", decoded.form.name());
    }
    for (site, guard) in sites {
        let _ = write!(pending.text, " {{{site}}}");
        pending.guards.extend(guard);
    }
    pending.text.push('\n');
    if !reads.is_empty() {
        pending.text.push_str("        in");
        for &(slot, guarded) in &reads {
            let observed = slot_label(slot);
            let _ = write!(pending.text, " r{slot}:{observed}");
            if guarded {
                // SAFETY: slots of the running frame.
                let address = unsafe { st.base.add(slot) }.addr();
                if trace.known.get(&address) != Some(&observed) {
                    pending.guards.push(format!("r{slot} is {observed}"));
                    trace.known.insert(address, observed.clone());
                }
                pending.inputs.push(observed);
            }
        }
        pending.text.push('\n');
    }
    trace.instructions += 1;
    trace.pending = Some(pending);
    true
}

/// The text recorder's step after the instruction [`text_before`] logged ran with outcome
/// `ctl` ([`RecordSink::after`]).
///
/// It runs before the unwinder. It aborts on an exception or when the loop's frame returned
/// or yielded; otherwise it logs the written registers' types, the branch outcome, the guards
/// and the snapshot.
///
/// # Safety
/// `st` is the state the instruction's body left.
unsafe fn text_after(st: &St, ctl: Ctl) {
    // SAFETY: drivers pass the running thread; nothing else borrows its state here.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let th_depth = vm.rt.th.depth;
    let Some(trace) = vm
        .shared
        .get_mut()
        .hot
        .recorder
        .as_deref_mut()
        .and_then(|recorder| recorder.trace.as_deref_mut())
    else {
        return;
    };
    let Some(mut pending) = trace.pending.take() else {
        return;
    };
    if ctl == Ctl::Raise {
        trace.text.push_str(&pending.text);
        finish(vm, false, "exception");
        return;
    }
    if th_depth < trace.depth {
        trace.text.push_str(&pending.text);
        finish(vm, false, "loop frame left");
        return;
    }
    let rt = &vm.rt;
    let Some(trace) = vm
        .shared
        .get_mut()
        .hot
        .recorder
        .as_deref_mut()
        .and_then(|recorder| recorder.trace.as_deref_mut())
    else {
        return;
    };
    let same_frame = st.base == pending.base;
    if same_frame {
        let numeric = is_numeric(pending.op)
            && pending
                .inputs
                .iter()
                .all(|input| matches!(input.as_str(), "int" | "float" | "bool"));
        let mut outputs = Vec::new();
        for &register in &pending.writes {
            // SAFETY: verified operands name slots of the running frame.
            let (address, value) = unsafe {
                let slot = st.base.add(register);
                (slot.addr(), *slot)
            };
            let observed = label(rt, value);
            let source_known = pending.move_source.and_then(|source| {
                // SAFETY: as above.
                let address = unsafe { st.base.add(source) }.addr();
                trace.known.get(&address).cloned()
            });
            let stable = match pending.op {
                Op::LOAD_SMALLINT
                | Op::LOAD_CONST
                | Op::LOAD_NONE
                | Op::LOAD_BOOL
                | Op::NOT
                | Op::CMP_IS
                | Op::CMP_IS_NOT => true,
                Op::MOVE => source_known.is_some(),
                _ => numeric && matches!(observed.as_str(), "int" | "float" | "bool"),
            };
            if stable {
                trace.known.insert(address, observed.clone());
            } else {
                trace.known.remove(&address);
            }
            if numeric && observed == "int" {
                match arith_operator(pending.op) {
                    Some(0 | 1 | 2 | 5 | 7 | 8) => pending.guards.push("no int overflow".into()),
                    _ if pending.op == Op::NEG => pending.guards.push("no int overflow".into()),
                    _ => {}
                }
            }
            outputs.push(format!(" r{register}:{observed}"));
        }
        if numeric && matches!(arith_operator(pending.op), Some(4..=6)) {
            pending.guards.push("divisor nonzero".into());
        }
        for &register in &pending.window_writes {
            // SAFETY: as above.
            let address = unsafe { st.base.add(register) }.addr();
            trace.known.remove(&address);
        }
        if !outputs.is_empty() {
            pending.text.push_str("        out");
            for output in outputs {
                pending.text.push_str(&output);
            }
            pending.text.push('\n');
        }
        if let Some(target) = pending.target {
            // SAFETY: `st.pc` is the next instruction's first word in the frame's code.
            let next = unsafe { running_code(st).pc_of(st.pc) };
            let (taken, other) = if next == pending.fallthrough {
                ("not taken", target)
            } else {
                ("taken", pending.fallthrough)
            };
            pending
                .guards
                .push(format!("branch {taken} (exit: pc {other})"));
        }
    }
    for guard in &pending.guards {
        let _ = writeln!(pending.text, "        guard {guard}");
    }
    if !pending.guards.is_empty() {
        let _ = writeln!(pending.text, "        {}", pending.snapshot);
        trace.exits += 1;
        trace.guards += pending.guards.len() as u32;
    }
    trace.text.push_str(&pending.text);
}
