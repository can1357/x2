//! Tracebacks and frame objects, and CPython's printing of uncaught exceptions.
//!
//! # Representation
//!
//! A traceback is a chain of `traceback` objects, one per frame an exception passed through,
//! outermost first (CPython's order: the entry recorded last is the head and its `tb_next`
//! is the frame it came from). Each holds what the unwinder knows cheaply, the pair the
//! frame was executing: its function and the word offset `pc` of the instruction that
//! raised (or of the call it was in). Everything else is derived when Python code asks:
//!
//! | Attribute | Derivation |
//! |---|---|
//! | `tb_next` | the next entry, or `None`; settable to a traceback or `None` (no loops) |
//! | `tb_lineno` | the code's position table at `pc` (`None` when the instruction has no line) |
//! | `tb_lasti` | `2 * pc`: one `co_positions()`/`co_code` unit per code word, so `tb_lasti // 2` indexes them |
//! | `tb_frame` | a `frame` object made on first access and cached: `f_code`, `f_globals`, `f_builtins` from the function, `f_lineno`/`f_lasti` from `pc`; its slots are gone by then, so `f_locals` (a `FrameLocalsProxy` for function code) shows no locals and `f_back` is `None` |
//!
//! [`live_frame`] makes `frame` objects for frames still on the stack (`sys._getframe`), for
//! the whole chain at once (`f_back` is the caller's). A running frame has at most one frame
//! object: it is kept in a registry by `BASE` while the frame runs, so `sys._getframe()` returns
//! the same object every time, and when the frame is popped (`RETURN`, the unwinder, an unrun
//! `ENTRY` frame) the object receives a copy of its fixed slots ([`release_frame_object`];
//! `PY` and `ENTRY` frames carry [`crate::frame::INFO_FRAME_OBJECT`] so their `RETURN` needs
//! no lookup). `f_locals` is the namespace itself for module and class bodies; for functions
//! it is a `FrameLocalsProxy` (PEP 667, [`FRAME_LOCALS_PROXY_TYPE`]) reading and writing the
//! running frame's slots and cells, then the copy, plus the frame object's extra locals. A
//! running generator's frame in that chain is its [`generator_frame`]. While tracing, a frame
//! object handed out by the tracer is the one reused ([`crate::trace::cached_frame`]).
//!
//! [`generator_frame`] is a generator's, coroutine's or async generator's frame
//! (`gi_frame`, `cr_frame`, `ag_frame`): one object per generator, made on first access and
//! cached, reading the generator's live state on every access: `f_locals` is a proxy over the
//! slot image (over the stack frame while running), `f_lineno`/`f_lasti` are the first
//! instruction before the first resume, the suspended `YIELD` while suspended, the executing
//! instruction while running, and the last `YIELD` once finished; `f_back` is the resumer's
//! frame while running, else `None`. A generator whose frame object exists keeps its image
//! when it finishes, so the frame still shows the last locals.
//!
//! `frame` attributes: `f_code`, `f_globals`, `f_builtins`, `f_locals`, `f_lineno`,
//! `f_lasti` (`f_lineno` is settable while tracing: [`crate::trace::set_f_lineno`]), `f_back`,
//! `f_trace` (the local trace function `sys.settrace` events call; stores notify
//! [`crate::trace::note_frame_trace`]), `f_trace_lines` (initially `True`) and
//! `f_trace_opcodes` (initially `False`; both accept only bools), `clear()` (drops the locals;
//! `RuntimeError: cannot clear an executing frame` while the frame runs; for a
//! generator's frame: closes a fresh generator, `RuntimeError: cannot clear a suspended
//! frame` / `cannot clear an executing frame`, drops a finished one's image).
//!
//! # Printing
//!
//! [`format_exception`] renders an exception as CPython's default `sys.excepthook` does:
//! the cause or context chain first (with the "direct cause" / "During handling" lines,
//! honouring `__suppress_context__`), each exception's `Traceback (most recent call last):`
//! header and `File "…", line N, in NAME` entries with their source line (runs of more than
//! three identical entries collapse into `[Previous line repeated N more times]`),
//! `SyntaxError` locations, the `Type: message` line (the type qualified by its module unless
//! that is `builtins` or `__main__`), then `__notes__`. PEP 657 ranges use the parser's
//! expression spans and Unicode display widths; exception groups retain their tree margins.
//! Source lines come from the file; a `<…>` filename has none unless `linecache` holds lines
//! registered for that code object (`-c` commands register theirs).
//!
//! [`write_default_unraisable`] is CPython 3.15's default unraisable report: the header
//! line, then the exception as [`format_exception`] renders it; while the interpreter
//! finalizes, CPython's C writer instead: the traceback without carets or chained
//! exceptions, then `Type: str(value)` (the colon even for an empty message), no notes and
//! no group tree.

use core::fmt::Write;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::iter::repeat_n;

use abi::{FUNC_SLOT, FrameInfo, FrameKind, FrameRet, INFO_SLOT, Ins, RET_SLOT, Value};
use compiler::{CellSource, Location};
use frontend::ast::{Ast, Expr, ExprId, Mod, Mode, Stmt};
use frontend::lex::SourceKind;
use frontend::parse;
use objects::dict::{self, Dict};
use objects::list::List;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, TypeFlags, attribute, container,
    exceptions, instance, int, intern, list, mro, number, repr, slots,
};

use crate::call;
use crate::cell::ClosureCell;
use crate::code::Code;
use crate::frame::{caller_of, header};
use crate::function::Function;
use crate::generator::{self, AnyGen, GenState};
use crate::registry::StateKey;
use crate::registry::TypeKey;
use crate::source;
use crate::state::VmThread;

mod locals_proxy;

pub use locals_proxy::FRAME_LOCALS_PROXY_TYPE;

/// The `traceback` type.
pub static TRACEBACK_TYPE: TypeKey = TypeKey::new("traceback");
/// The `frame` type.
pub static FRAME_TYPE: TypeKey = TypeKey::new("frame");
/// The type of `sys.unraisablehook`'s argument.
pub static UNRAISABLE_HOOK_ARGS_TYPE: TypeKey = TypeKey::new("UnraisableHookArgs");

/// `traceback` fields.
const TB_NEXT: usize = 0;
const TB_FUNCTION: usize = 1;
const TB_PC: usize = 2;
const TB_FRAME: usize = 3;
/// `tb_lineno` given to `TracebackType(...)` (an int), else unset.
const TB_LINENO: usize = 4;
/// `tb_lasti` given to `TracebackType(...)` (an int), else unset.
const TB_LASTI: usize = 5;
const TB_FIELDS: u16 = 6;

/// `frame` fields.
const F_FUNCTION: usize = 0;
const F_PC: usize = 1;
const F_LOCALS: usize = 2;
const F_BACK: usize = 3;
const F_TRACE: usize = 4;
/// The generator a generator's frame belongs to, else `None`.
const F_GENERATOR: usize = 5;
/// `f_trace_lines`: `True` or `False`.
const F_TRACE_LINES: usize = 6;
/// `f_trace_opcodes`: `True` or `False`.
const F_TRACE_OPCODES: usize = 7;
/// While the frame runs: its `BASE` address (an int, the [`LIVE_FRAMES`] key), else `None`.
const F_LIVE: usize = 8;
/// `f_locals` keys that are not locals of the code (PEP 667's extra locals), a dict or `None`.
const F_EXTRA: usize = 9;
const F_FIELDS: u16 = 10;

/// The frame objects of running frames, by `BASE` address. A frame leaves it, handing its
/// slots to its frame object, when it is popped ([`release_frame_object`]).
static LIVE_FRAMES: StateKey = StateKey::new("traceback.live_frames");
/// How many `CONT` frames are in [`LIVE_FRAMES`] (an int; unset is zero): their `RETURN`
/// cannot carry [`crate::frame::INFO_FRAME_OBJECT`], so it checks this count instead.
static CONT_FRAME_OBJECTS: StateKey = StateKey::new("traceback.cont_frame_objects");

/// `UnraisableHookArgs` fields, in CPython's order.
const U_EXC_TYPE: usize = 0;
const U_EXC_VALUE: usize = 1;
const U_EXC_TRACEBACK: usize = 2;
const U_ERR_MSG: usize = 3;
const U_OBJECT: usize = 4;
const U_FIELDS: u16 = 5;

/// Read-only getters for the `UnraisableHookArgs` fields.
macro_rules! hook_args_getters {
    ($($getter:ident = $index:ident;)*) => {$(
        fn $getter(rt: &mut Rt, this: Value) -> PyResult<Value> {
            Ok(field(rt, this, $index))
        }
    )*};
}

hook_args_getters! {
    hook_exc_type = U_EXC_TYPE;
    hook_exc_value = U_EXC_VALUE;
    hook_exc_traceback = U_EXC_TRACEBACK;
    hook_err_msg = U_ERR_MSG;
    hook_object = U_OBJECT;
}

/// The namespace of `UnraisableHookArgs`.
static UNRAISABLE_HOOK_ARGS_METHODS: &[MethodDef] = &[
    MethodDef::getter("exc_type", hook_exc_type),
    MethodDef::getter("exc_value", hook_exc_value),
    MethodDef::getter("exc_traceback", hook_exc_traceback),
    MethodDef::getter("err_msg", hook_err_msg),
    MethodDef::getter("object", hook_object),
];

/// The namespace of `traceback`.
static TRACEBACK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(tb_new)),
    MethodDef::getset("tb_next", tb_next, set_tb_next),
    MethodDef::getter("tb_frame", tb_frame),
    MethodDef::getter("tb_lineno", tb_lineno),
    MethodDef::getter("tb_lasti", tb_lasti),
];

/// The namespace of `frame`.
static FRAME_METHODS: &[MethodDef] = &[
    MethodDef::getter("f_code", f_code),
    MethodDef::getter("f_globals", f_globals),
    MethodDef::getter("f_builtins", f_builtins),
    MethodDef::getter("f_locals", f_locals),
    MethodDef::getset("f_lineno", f_lineno, crate::trace::set_f_lineno),
    MethodDef::getter("f_lasti", f_lasti),
    MethodDef::getter("f_back", f_back),
    MethodDef::getset("f_trace", f_trace, set_f_trace),
    MethodDef::getset("f_trace_lines", f_trace_lines, set_f_trace_lines),
    MethodDef::getset("f_trace_opcodes", f_trace_opcodes, set_f_trace_opcodes),
    MethodDef::method("clear", NativeFn::NoArgs(f_clear)),
    MethodDef::method("__repr__", NativeFn::NoArgs(f_repr)),
];

/// Creates the `traceback` and `frame` types and registers them under [`TRACEBACK_TYPE`]
/// and [`FRAME_TYPE`].
pub fn init(vm: &mut VmThread) -> PyResult<()> {
    let rt = &mut vm.rt;
    let traceback = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "traceback",
            module: "builtins",
            doc: Some("Create a new traceback object."),
            layout: instance::layout(TB_FIELDS),
            flags: TypeFlags::NONE,
            methods: TRACEBACK_METHODS,
        },
        &[],
    )?;
    rt.set_traceback_type(traceback);
    let frame = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "frame",
            module: "builtins",
            doc: None,
            layout: instance::layout(F_FIELDS),
            flags: TypeFlags::NONE,
            methods: FRAME_METHODS,
        },
        &[],
    )?;
    let hook_args = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "UnraisableHookArgs",
            module: "sys",
            doc: None,
            layout: instance::layout(U_FIELDS),
            flags: TypeFlags::NONE,
            methods: UNRAISABLE_HOOK_ARGS_METHODS,
        },
        &[],
    )?;
    vm.register_type(&TRACEBACK_TYPE, traceback);
    vm.register_type(&FRAME_TYPE, frame);
    vm.register_type(&UNRAISABLE_HOOK_ARGS_TYPE, hook_args);
    locals_proxy::install(vm)
}

/// The `LIVE_FRAMES` key of the frame at `base`.
fn base_key(rt: &mut Rt, base: *mut Value) -> PyResult<Value> {
    int::from_i64(rt, base.expose_provenance() as i64)
}

/// The `BASE` of a running frame from its frame object's `F_LIVE` word.
fn live_base(live: Value) -> Option<*mut Value> {
    let address = int::to_i64(live)?;
    Some(core::ptr::with_exposed_provenance_mut(address as usize))
}

fn live_frames(vm: &mut VmThread) -> PyResult<Gc<Dict>> {
    if let Some(registry) = Gc::<Dict>::exact(vm.state(&LIVE_FRAMES)) {
        return Ok(registry);
    }
    let registry = dict::new(&mut vm.rt)?;
    vm.set_state(&LIVE_FRAMES, registry);
    Ok(Gc::<Dict>::exact(registry).expect("new dict"))
}

/// True while some running frame has a frame object.
fn has_live_frame_objects(vm: &VmThread) -> bool {
    Gc::<Dict>::exact(vm.state(&LIVE_FRAMES)).is_some_and(|registry| dict::len(registry) != 0)
}

fn cont_frame_objects(vm: &VmThread) -> i64 {
    let count = vm.state(&CONT_FRAME_OBJECTS);
    if count.is_int() { count.as_int() } else { 0 }
}

/// True while some running `CONT` frame has a frame object: a `CONT` frame's `RETURN` then
/// calls [`release_on_return`].
pub fn has_cont_frame_objects(vm: &VmThread) -> bool {
    cont_frame_objects(vm) != 0
}

/// Whether the frame at `base` may have a frame object: the [`crate::frame::INFO_FRAME_OBJECT`]
/// flag of a `PY` or `ENTRY` frame, the `CONT` count for a `CONT` frame, never for `GEN`.
///
/// # Safety
/// `base` is a live frame.
unsafe fn may_have_frame_object(vm: &VmThread, base: *mut Value) -> bool {
    // SAFETY: caller contract: the header words exist.
    let (ret, info) = unsafe {
        (
            FrameRet::from_value(header(base, RET_SLOT)),
            FrameInfo::from_value(header(base, INFO_SLOT)),
        )
    };
    match ret.kind() {
        FrameKind::Py | FrameKind::Entry => info.flags() & crate::frame::INFO_FRAME_OBJECT != 0,
        FrameKind::Cont => has_cont_frame_objects(vm),
        FrameKind::Gen => false,
    }
}

/// The frame object of the running frame at `base` that runs `function`, if it has one.
fn registered_frame(
    vm: &mut VmThread,
    base: *mut Value,
    function: Value,
) -> PyResult<Option<Value>> {
    if !has_live_frame_objects(vm) {
        return Ok(None);
    }
    let registry = live_frames(vm)?;
    let key = base_key(&mut vm.rt, base)?;
    let frame = dict::lookup(&mut vm.rt, registry, key)?;
    Ok(frame.filter(|&frame| field(&vm.rt, frame, F_FUNCTION) == function))
}

/// Makes `frame` the frame object of the running frame at `base`: `f_locals` then reads and
/// writes its slots until it is popped. `PY` and `ENTRY` frames carry
/// [`crate::frame::INFO_FRAME_OBJECT`] so their `RETURN` notices without a lookup.
///
/// # Safety
/// `base` is a live frame.
unsafe fn register_live(vm: &mut VmThread, base: *mut Value, frame: Value) -> PyResult<()> {
    // SAFETY: caller contract: the header words exist.
    if FrameRet::from_value(unsafe { header(base, RET_SLOT) }).kind() == FrameKind::Gen {
        // A generator's frame leaves the stack at every `YIELD`; its frame object reads the
        // generator instead.
        return Ok(());
    }
    let registry = live_frames(vm)?;
    let key = base_key(&mut vm.rt, base)?;
    dict::setitem(&mut vm.rt, registry, key, frame)?;
    set_field(&vm.rt, frame, F_LIVE, key);
    // SAFETY: caller contract: the header words exist.
    let kind = FrameRet::from_value(unsafe { header(base, RET_SLOT) }).kind();
    if kind == FrameKind::Cont {
        let count = Value::int(cont_frame_objects(vm) + 1).expect("a frame count");
        vm.set_state(&CONT_FRAME_OBJECTS, count);
    }
    // SAFETY: caller contract: the header words exist.
    unsafe {
        if matches!(kind, FrameKind::Py | FrameKind::Entry) {
            let info = FrameInfo::from_value(header(base, INFO_SLOT));
            let flagged = FrameInfo::new(
                info.ret_dst() as u16,
                info.flags() | crate::frame::INFO_FRAME_OBJECT,
                info.nargs() as u32,
            );
            base.offset(INFO_SLOT).write(flagged.to_value());
        }
    }
    Ok(())
}

/// Hands the slots of the frame at `base`, which is being popped, to its frame object.
///
/// The frame object, if any, keeps a copy of the fixed slots (CPython's `take_ownership`), so
/// `f_locals` keeps showing the final locals. Never fails: a pending exception is preserved,
/// an allocation failure drops the copy.
///
/// # Safety
/// `base` is the published innermost frame, still intact.
pub unsafe fn release_frame_object(vm: &mut VmThread, base: *mut Value) {
    // SAFETY: caller contract.
    if !has_live_frame_objects(vm) || !unsafe { may_have_frame_object(vm, base) } {
        return;
    }
    let pending = vm.rt.is_pending().then(|| vm.rt.take_exception());
    let released = (|| -> PyResult<()> {
        let registry = live_frames(vm)?;
        let key = base_key(&mut vm.rt, base)?;
        let Some(frame) = dict::lookup(&mut vm.rt, registry, key)? else {
            return Ok(());
        };
        dict::delitem(&mut vm.rt, registry, key)?;
        set_field(&vm.rt, frame, F_LIVE, Value::NONE);
        // SAFETY: caller contract: the header words exist.
        if FrameRet::from_value(unsafe { header(base, RET_SLOT) }).kind() == FrameKind::Cont {
            let count = Value::int(cont_frame_objects(vm) - 1).expect("a frame count");
            vm.set_state(&CONT_FRAME_OBJECTS, count);
        }
        let code = Gc::<Function>::exact(field(&vm.rt, frame, F_FUNCTION))
            .expect("frames hold functions")
            .code();
        if code.locals_slot().is_none() {
            // SAFETY: caller contract: the frame's fixed slots are intact.
            let slots = unsafe { core::slice::from_raw_parts(base, code.nlocals()) };
            let copy = list::from_slice(&mut vm.rt, slots)?;
            set_field(&vm.rt, frame, F_LOCALS, copy);
        }
        Ok(())
    })();
    if released.is_err() {
        vm.rt.clear_exception();
    }
    if let Some(exception) = pending {
        let _ = vm.rt.raise_value(exception);
    }
}

/// Published slow path of `RETURN` from a frame that has a frame object: hands its slots
/// over ([`release_frame_object`]) and returns `value`'s bits unchanged.
///
/// # Safety
/// `th` is the running thread with the returning frame's `pc` and `base` published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn release_on_return(th: *mut abi::Thread, value: Value) -> u64 {
    // SAFETY: the handler published this interpreter's active state.
    let vm = unsafe { VmThread::from_thread(th) };
    let base = vm.rt.th.base;
    // SAFETY: the published base is the returning frame, not yet popped.
    unsafe { release_frame_object(vm, base) };
    value.to_bits()
}

/// A field of one of this module's objects (`UNBOUND` reads as `None`).
fn field(rt: &Rt, object: Value, index: usize) -> Value {
    let value = rt
        .fields(object)
        .map_or(Value::NONE, |fields| fields.get(index));
    if value.is_unbound() {
        Value::NONE
    } else {
        value
    }
}

/// Stores a field of one of this module's objects.
fn set_field(rt: &Rt, object: Value, index: usize, value: Value) {
    if let Some(fields) = rt.fields(object) {
        fields.set(rt, index, value);
    }
}

/// A new instance of one of this module's types.
fn new_object(vm: &mut VmThread, key: &'static TypeKey) -> PyResult<Value> {
    let ty = vm
        .registered_type(key)
        .expect("traceback types exist after start-up");
    instance::new(&mut vm.rt, ty)
}

/// A traceback entry for `function` at word offset `pc`, in front of `next` (a traceback
/// or `None`): what the unwinder records per frame.
pub fn new_entry(vm: &mut VmThread, next: Value, function: Value, pc: u32) -> PyResult<Value> {
    let entry = new_object(vm, &TRACEBACK_TYPE)?;
    let rt = &vm.rt;
    set_field(rt, entry, TB_NEXT, next);
    set_field(rt, entry, TB_FUNCTION, function);
    set_field(
        rt,
        entry,
        TB_PC,
        Value::int(i64::from(pc)).expect("code offsets fit an immediate int"),
    );
    Ok(entry)
}

/// CPython's `_PyTraceBack_FromFrame(next, frame)`: a traceback entry for a frame object.
///
/// The entry is at the frame's current position (`tb_frame` is `frame`), in front of `next`
/// (a traceback or `None`). For the C API's `PyTraceBack_Here` and `PyErr_WriteUnraisable`.
///
/// # Errors
/// `SystemError` when `frame` is not a frame object; allocation failure.
pub fn new_entry_for_frame(vm: &mut VmThread, next: Value, frame: Value) -> PyResult<Value> {
    if !vm.is_registered_exact(frame, &FRAME_TYPE) {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "bad argument to internal function"));
    }
    let function = field(&vm.rt, frame, F_FUNCTION);
    let pc = field(&vm.rt, frame, F_PC);
    let pc = if pc.is_int() {
        u32::try_from(pc.as_int()).unwrap_or(0)
    } else {
        0
    };
    let entry = new_entry(vm, next, function, pc)?;
    set_field(&vm.rt, entry, TB_FRAME, frame);
    Ok(entry)
}

/// CPython's `PyTraceBack_Print` text for `traceback`.
///
/// `Traceback (most recent call last):` and the entries as the C printer shows them (source
/// lines without carets, honouring `sys.tracebacklimit`); empty for `None` or a traceback with
/// no printable entry.
pub fn format_traceback_plain(vm: &mut VmThread, traceback: Value) -> String {
    let pending = vm.rt.take_exception();
    let annotated = vm.last_annotated();
    let mut printer = traceback_printer(vm);
    printer.plain = true;
    let mut frames = String::new();
    printer.entries(vm, traceback, &mut frames);
    vm.rt.clear_exception();
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
    vm.set_last_annotated(annotated);
    if frames.is_empty() {
        frames
    } else {
        format!("Traceback (most recent call last):\n{frames}")
    }
}

/// `TracebackType(tb_next, tb_frame, tb_lasti, tb_lineno)` (CPython's `tb_new`).
fn tb_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAMES: [&str; 4] = ["tb_next", "tb_frame", "tb_lasti", "tb_lineno"];
    let names = Gc::<Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > NAMES.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "traceback() takes at most 4 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut bound = [None; 4];
    for (slot, value) in bound.iter_mut().zip(&args[..positional]) {
        *slot = Some(*value);
    }
    if let Some(names) = names {
        for index in 0..keywords {
            let name = text_of(tuple::item(names, index));
            if let Some(position) = NAMES.iter().position(|known| *known == name)
                && bound[position].is_none()
            {
                bound[position] = Some(args[positional + index]);
            }
        }
    }
    let mut values = [Value::NONE; 4];
    for (position, (value, given)) in values.iter_mut().zip(bound).enumerate() {
        let Some(given) = given else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "traceback() missing required argument '{}' (pos {})",
                    NAMES[position],
                    position + 1
                ),
            ));
        };
        *value = given;
    }
    let [next, frame, lasti, lineno] = values;
    let vm = vm_of(rt);
    if !next.is_none() && !is_traceback(vm, next) {
        let name = vm.rt.type_name(next);
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("expected traceback object or None, got '{name}'"),
        ));
    }
    if !vm.is_registered_exact(frame, &FRAME_TYPE) {
        let name = vm.rt.type_name(frame);
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("traceback() argument 'tb_frame' must be frame, not {name}"),
        ));
    }
    let lasti = c_int_value(&mut vm.rt, lasti)?;
    let lineno = c_int_value(&mut vm.rt, lineno)?;
    let Some(ty) = Gc::<objects::Type>::downcast(class) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "traceback.__new__(X): X is not a type object",
        ));
    };
    let entry = instance::new(&mut vm.rt, ty)?;
    let rt = &vm.rt;
    set_field(rt, entry, TB_NEXT, next);
    set_field(rt, entry, TB_FUNCTION, field(rt, frame, F_FUNCTION));
    let pc = if lasti >= 0 { i64::from(lasti / 2) } else { 0 };
    set_field(rt, entry, TB_PC, Value::int(pc).expect("small offset"));
    set_field(rt, entry, TB_FRAME, frame);
    set_field(
        rt,
        entry,
        TB_LASTI,
        Value::int(i64::from(lasti)).expect("C int"),
    );
    set_field(
        rt,
        entry,
        TB_LINENO,
        Value::int(i64::from(lineno)).expect("C int"),
    );
    Ok(entry)
}

/// `PyLong_AsInt` after `__index__`: a C int, `OverflowError` outside its range.
fn c_int_value(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let exact = number::index(rt, value)?;
    int::to_i64(exact)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// [`new_entry`] for the live frame at `base`, which runs `function` at `pc`.
///
/// When the pending exception is a `NameError` and this is its first entry (`next` is
/// `None`: the frame that raised it), the entry's `tb_frame` is made now with a snapshot of
/// the frame's locals, so `traceback`'s "Did you mean" search sees them (`totl` →
/// `'total'`, `x` → `'self.x'`) as it sees CPython's still-alive frame. Other entries are
/// plain [`new_entry`]s: no snapshot cost on the common path.
///
/// # Safety
/// `base` is the live frame running `function`.
pub unsafe fn new_entry_at(
    vm: &mut VmThread,
    next: Value,
    function: Value,
    pc: u32,
    base: *mut Value,
) -> PyResult<Value> {
    let entry = new_entry(vm, next, function, pc)?;
    let exception = vm.rt.exception_value();
    let name_error = !exception.is_none()
        && mro::is_subtype(vm.rt.type_of(exception), vm.rt.ty(BuiltinType::NameError));
    if !next.is_none() || !name_error {
        return Ok(entry);
    }
    let Some(code) = Gc::<Function>::exact(function).map(|function| function.code()) else {
        return Ok(entry);
    };
    // SAFETY: caller contract: `base` is live and runs `function`, whose code is `code`.
    let locals = unsafe { locals_of(vm, base, function, code)? };
    let offset = Value::int(i64::from(pc)).unwrap_or(Value::NONE);
    let frame = new_frame(vm, function, offset, locals, Value::NONE)?;
    set_field(&vm.rt, entry, TB_FRAME, frame);
    Ok(entry)
}

/// True when `value` is a traceback entry.
fn is_traceback(vm: &VmThread, value: Value) -> bool {
    vm.is_registered_exact(value, &TRACEBACK_TYPE)
}

/// The code and word offset an entry or frame object refers to.
fn code_and_pc(
    rt: &Rt,
    object: Value,
    function_field: usize,
    pc_field: usize,
) -> Option<(Gc<Function>, u32)> {
    let function = Gc::<Function>::exact(field(rt, object, function_field))?;
    let pc = field(rt, object, pc_field);
    pc.is_int().then(|| (function, pc.as_int() as u32))
}

/// The source line of `code` at `pc`, or 0.
fn line_at(code: &Code, pc: u32) -> u32 {
    code.location(pc).line
}

/// `Some(line)` as an int, `None` for line 0.
fn line_value(line: u32) -> Value {
    if line == 0 {
        Value::NONE
    } else {
        Value::int(i64::from(line)).unwrap_or(Value::NONE)
    }
}

/// The interpreter state of a native method's runtime.
const fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: these methods run only on runtimes `VmThread::new` created.
    unsafe { VmThread::from_rt(rt) }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn tb_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, TB_NEXT))
}

fn set_tb_next(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete tb_next attribute"));
    };
    let vm = vm_of(rt);
    if !value.is_none() && !is_traceback(vm, value) {
        let name = vm.rt.type_name(value);
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("expected traceback object or None, got '{name}'"),
        ));
    }
    let mut cursor = value;
    while !cursor.is_none() {
        if cursor == this {
            return Err(vm.rt.raise(Exc::ValueError, "traceback loop detected"));
        }
        cursor = field(&vm.rt, cursor, TB_NEXT);
    }
    set_field(&vm.rt, this, TB_NEXT, value);
    Ok(())
}

fn tb_frame(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cached = field(rt, this, TB_FRAME);
    if !cached.is_none() {
        return Ok(cached);
    }
    let vm = vm_of(rt);
    let function = field(&vm.rt, this, TB_FUNCTION);
    let pc = field(&vm.rt, this, TB_PC);
    let locals = dict::new(&mut vm.rt)?;
    let frame = new_frame(vm, function, pc, locals, Value::NONE)?;
    set_field(&vm.rt, this, TB_FRAME, frame);
    Ok(frame)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn tb_lineno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let explicit = field(rt, this, TB_LINENO);
    if explicit.is_int() {
        return Ok(explicit);
    }
    Ok(
        code_and_pc(rt, this, TB_FUNCTION, TB_PC).map_or(Value::NONE, |(function, pc)| {
            line_value(line_at(&function.code(), pc))
        }),
    )
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn tb_lasti(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let explicit = field(rt, this, TB_LASTI);
    if explicit.is_int() {
        return Ok(explicit);
    }
    let pc = field(rt, this, TB_PC);
    Ok(if pc.is_int() {
        Value::int(pc.as_int() * 2).unwrap_or(Value::NONE)
    } else {
        Value::NONE
    })
}

/// A `frame` object.
fn new_frame(
    vm: &mut VmThread,
    function: Value,
    pc: Value,
    locals: Value,
    back: Value,
) -> PyResult<Value> {
    let frame = new_object(vm, &FRAME_TYPE)?;
    let rt = &vm.rt;
    set_field(rt, frame, F_FUNCTION, function);
    set_field(rt, frame, F_PC, pc);
    set_field(rt, frame, F_LOCALS, locals);
    set_field(rt, frame, F_BACK, back);
    set_field(rt, frame, F_TRACE, Value::NONE);
    set_field(rt, frame, F_GENERATOR, Value::NONE);
    set_field(rt, frame, F_TRACE_LINES, Value::TRUE);
    set_field(rt, frame, F_TRACE_OPCODES, Value::FALSE);
    set_field(rt, frame, F_LIVE, Value::NONE);
    set_field(rt, frame, F_EXTRA, Value::NONE);
    Ok(frame)
}

/// The frame object of a generator, coroutine or async generator.
///
/// `gi_frame`, `cr_frame`, `ag_frame`: the same object on every call while `object` is
/// created, suspended or running (made on first access), `None` once it is finished. See the
/// module docs for what its attributes read.
pub fn generator_frame(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    if object.state() == GenState::Finished {
        return Ok(Value::NONE);
    }
    let cached = object.frame();
    if !cached.is_none() {
        return Ok(cached);
    }
    let function = object.func().value(&vm.rt);
    let frame = new_frame(vm, function, Value::NONE, Value::NONE, Value::NONE)?;
    set_field(&vm.rt, frame, F_GENERATOR, object.value());
    object.set_frame(&vm.rt, frame);
    Ok(frame)
}

/// A frame object for `function` that is not on the stack (`PyFrame_New`): positioned at
/// its first instruction, with `locals` as `f_locals` and no caller.
pub fn detached_frame(vm: &mut VmThread, function: Gc<Function>, locals: Value) -> PyResult<Value> {
    let function = function.value(&vm.rt);
    let pc = Value::int(0).unwrap_or(Value::NONE);
    new_frame(vm, function, pc, locals, Value::NONE)
}

/// The generator a frame object belongs to, if it is a generator's frame.
fn generator_of(rt: &Rt, this: Value) -> Option<AnyGen> {
    AnyGen::downcast(field(rt, this, F_GENERATOR))
}

/// The base of `object`'s `GEN` frame and the instruction it is executing, found by walking
/// the stack from the published frame; `None` when it is not on the stack.
fn running_frame(vm: &VmThread, object: AnyGen) -> Option<(*mut Value, *const Ins)> {
    let (mut base, mut pc) = (vm.rt.th.base, vm.rt.th.pc);
    loop {
        // SAFETY: the published base is a live frame (or the sentinel), and so is every
        // caller `caller_of` returns.
        if !unsafe { header(base, FUNC_SLOT) }.is_func() {
            return None;
        }
        // SAFETY: as above; a frame with a function has its header and slot 0.
        let found = unsafe {
            FrameRet::from_value(header(base, RET_SLOT)).kind() == FrameKind::Gen
                && base.read() == object.value()
        };
        if found {
            return Some((base, pc));
        }
        // SAFETY: as above.
        (base, pc) = unsafe { caller_of(base) }?;
    }
}

/// The function a frame object runs and the word offset it is at (generator frames read
/// their generator's state).
fn frame_position(vm: &VmThread, this: Value) -> Option<(Gc<Function>, u32)> {
    let rt = &vm.rt;
    let Some(object) = generator_of(rt, this) else {
        return code_and_pc(rt, this, F_FUNCTION, F_PC);
    };
    let function = object.func();
    let pc = match object.state() {
        GenState::Created => 0,
        GenState::Suspended | GenState::Finished => object.yield_pc(),
        GenState::Running => running_frame(vm, object).map_or_else(
            || object.yield_pc(),
            |(_, pc)| {
                // SAFETY: a running frame's PC points into its function's code.
                unsafe { function.code().pc_of(pc) }
            },
        ),
    };
    Some((function, pc))
}

/// The function a frame object runs.
fn frame_function(rt: &Rt, this: Value) -> Option<Gc<Function>> {
    Gc::<Function>::exact(field(rt, this, F_FUNCTION))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(frame_function(rt, this).map_or(Value::NONE, |function| function.code().value(rt)))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_globals(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(frame_function(rt, this).map_or(Value::NONE, |function| function.globals()))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_builtins(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(frame_function(rt, this).map_or(Value::NONE, |function| function.builtins()))
}

/// `f_locals`: the namespace itself for module and class bodies (and `exec` code), else a new
/// [`FRAME_LOCALS_PROXY_TYPE`] proxy viewing this frame (PEP 667).
fn f_locals(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let namespace_code = generator_of(&vm.rt, this).is_none()
        && frame_function(&vm.rt, this)
            .is_some_and(|function| function.code().locals_slot().is_some());
    if namespace_code {
        return Ok(field(&vm.rt, this, F_LOCALS));
    }
    locals_proxy::new_proxy(vm, this)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_lineno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(
        frame_position(vm_of(rt), this).map_or(Value::NONE, |(function, pc)| {
            line_value(line_at(&function.code(), pc))
        }),
    )
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_lasti(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(
        frame_position(vm_of(rt), this).map_or(Value::NONE, |(_, pc)| {
            Value::int(i64::from(pc) * 2).unwrap_or(Value::NONE)
        }),
    )
}

fn f_back(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(object) = generator_of(rt, this) else {
        return Ok(field(rt, this, F_BACK));
    };
    let vm = vm_of(rt);
    let Some((base, _)) = running_frame(vm, object) else {
        return Ok(Value::NONE);
    };
    // SAFETY: `base` is live, so is its caller with the PC it is executing.
    match unsafe { caller_of(base) } {
        // SAFETY: as above.
        Some((caller, pc)) => unsafe { live_frame(vm, caller, pc) },
        None => Ok(Value::NONE),
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_trace(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, F_TRACE))
}

fn set_f_trace(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    // `del frame.f_trace` resets it to `None` (CPython 3.14; bdb relies on it).
    let value = value.unwrap_or(Value::NONE);
    set_field(rt, this, F_TRACE, value);
    crate::trace::note_frame_trace(vm_of(rt), this);
    Ok(())
}

/// The local trace function of a frame object (`f_trace`), `None` when unset.
pub fn frame_trace(rt: &Rt, frame: Value) -> Value {
    field(rt, frame, F_TRACE)
}

/// True when a frame object reports `line` events (`f_trace_lines`).
pub fn frame_trace_lines(rt: &Rt, frame: Value) -> bool {
    field(rt, frame, F_TRACE_LINES) != Value::FALSE
}

/// True when a frame object reports `opcode` events (`f_trace_opcodes`).
pub fn frame_trace_opcodes(rt: &Rt, frame: Value) -> bool {
    field(rt, frame, F_TRACE_OPCODES) == Value::TRUE
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_trace_lines(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(frame_trace_lines(rt, this)))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters and setters"
)]
fn f_trace_opcodes(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(frame_trace_opcodes(rt, this)))
}

fn set_f_trace_lines(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set_trace_flag(rt, this, F_TRACE_LINES, value)
}

fn set_f_trace_opcodes(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set_trace_flag(rt, this, F_TRACE_OPCODES, value)
}

/// Stores a bool trace flag of a frame object (CPython's `T_BOOL` member rules).
fn set_trace_flag(rt: &mut Rt, this: Value, index: usize, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete numeric/char attribute"));
    };
    if value != Value::TRUE && value != Value::FALSE {
        return Err(rt.raise(Exc::TypeError, "attribute value type must be bool"));
    }
    set_field(rt, this, index, value);
    crate::trace::note_frame_trace(vm_of(rt), this);
    Ok(())
}

fn f_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if let Some(object) = generator_of(rt, this) {
        let message = match object.state() {
            GenState::Created => {
                generator::close(vm_of(rt), object)?;
                return Ok(Value::NONE);
            }
            GenState::Suspended => "cannot clear a suspended frame",
            GenState::Running => "cannot clear an executing frame",
            GenState::Finished => {
                for index in 0..object.nslots() {
                    // SAFETY: in range of the image; `None` is an immediate, so no barrier.
                    unsafe { object.slots().add(index).write(Value::NONE) };
                }
                return Ok(Value::NONE);
            }
        };
        return Err(rt.raise(Exc::RuntimeError, message));
    }
    if !field(rt, this, F_LIVE).is_none() {
        return Err(rt.raise(Exc::RuntimeError, "cannot clear an executing frame"));
    }
    let locals = dict::new(rt)?;
    set_field(rt, this, F_LOCALS, locals);
    set_field(rt, this, F_EXTRA, Value::NONE);
    Ok(Value::NONE)
}

fn f_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = match frame_position(vm_of(rt), this) {
        Some((function, pc)) => {
            let code = function.code();
            format!(
                "<frame at {:#x}, file '{}', line {}, code {}>",
                this.id(),
                text_of(code.filename()),
                line_at(&code, pc),
                text_of(code.name()),
            )
        }
        None => format!("<frame at {:#x}>", this.id()),
    };
    string::from_str(rt, &text)
}

/// `frame` objects for the live frame at `base`, executing the instruction at `pc`, and all
/// its callers (`sys._getframe`); see the module docs.
///
/// # Safety
/// `base` is a live frame and `pc` points into its code.
pub unsafe fn live_frame(vm: &mut VmThread, base: *mut Value, pc: *const Ins) -> PyResult<Value> {
    let mut chain = vec![(base, pc)];
    // SAFETY: every frame of the chain is live.
    while let Some(caller) = unsafe { caller_of(chain[chain.len() - 1].0) } {
        chain.push(caller);
    }
    let mut back = Value::NONE;
    for &(base, pc) in chain.iter().rev() {
        // SAFETY: a live frame holds its function and slots.
        let function = unsafe { header(base, FUNC_SLOT) };
        let code = Gc::<Function>::exact(function)
            .expect("frames hold functions")
            .code();
        let generator = if code.is_resumable() {
            // SAFETY: slot 0 of a live resumable frame is its generator.
            AnyGen::downcast(unsafe { base.read() })
        } else {
            None
        };
        if let Some(object) = generator {
            back = generator_frame(vm, object)?;
            continue;
        }
        // SAFETY: each live frame PC belongs to that frame's code.
        let offset = Value::int(i64::from(unsafe { code.pc_of(pc) })).unwrap_or(Value::NONE);
        // Module and class bodies show their namespace; function frames are read through
        // `FrameLocalsProxy`, so nothing is copied here.
        let locals = match code.locals_slot() {
            // SAFETY: a fixed slot of the live frame: its locals mapping.
            Some(slot) => unsafe { base.add(slot).read() },
            None => Value::NONE,
        };
        let existing = match registered_frame(vm, base, function)? {
            Some(frame) => Some(frame),
            // SAFETY: every frame of the chain is live.
            None => unsafe { crate::trace::cached_frame(vm, base, function) },
        };
        let frame = if let Some(frame) = existing {
            let rt = &vm.rt;
            set_field(rt, frame, F_PC, offset);
            set_field(rt, frame, F_LOCALS, locals);
            set_field(rt, frame, F_BACK, back);
            frame
        } else {
            let frame = new_frame(vm, function, offset, locals, back)?;
            crate::trace::remember_frame(vm, base, frame);
            frame
        };
        if field(&vm.rt, frame, F_LIVE).is_none() {
            // SAFETY: every frame of the chain is live.
            unsafe { register_live(vm, base, frame)? };
        }
        back = frame;
    }
    Ok(back)
}

/// `locals()` of the live frame at `base`: the namespace itself for module and class
/// bodies, else a fresh snapshot dict of its bound locals (cell contents included).
///
/// # Safety
/// `base` is a live frame (for example the published `th.base` seen from a native function).
pub unsafe fn frame_locals(vm: &mut VmThread, base: *mut Value) -> PyResult<Value> {
    // SAFETY: caller contract.
    let function = unsafe { header(base, FUNC_SLOT) };
    let code = Gc::<Function>::exact(function)
        .expect("frames hold functions")
        .code();
    // SAFETY: caller contract.
    let locals = unsafe { locals_of(vm, base, function, code)? };
    // `locals()` of a function frame is `dict(frame.f_locals)`: the extra locals follow.
    if code.locals_slot().is_none()
        && let Some(frame) = registered_frame(vm, base, function)?
        && let Some(extra) = Gc::<Dict>::exact(field(&vm.rt, frame, F_EXTRA))
    {
        let snapshot = Gc::<Dict>::exact(locals).expect("a snapshot dict");
        let extra = extra.value(&vm.rt);
        dict::update_mapping(&mut vm.rt, snapshot, extra)?;
    }
    Ok(locals)
}

/// A snapshot of a live frame's locals (see the module docs).
///
/// # Safety
/// `base` is a live frame running `function`, whose code is `code`.
unsafe fn locals_of(
    vm: &mut VmThread,
    base: *mut Value,
    function: Value,
    code: Gc<Code>,
) -> PyResult<Value> {
    if let Some(slot) = code.locals_slot() {
        // SAFETY: a fixed slot of the live frame: the locals mapping of a module or class body.
        return Ok(unsafe { base.add(slot).read() });
    }
    let locals = dict::new(&mut vm.rt)?;
    let namespace = Gc::<Dict>::exact(locals).expect("dict::new returns a dict");
    let closure = Gc::<Function>::exact(function)
        .and_then(|function| Gc::<Tuple>::downcast(function.closure()));
    for slot in 0..code.nlocals() {
        let name = code.slot_name(slot);
        if text_of(name).starts_with('.') {
            continue;
        }
        // SAFETY: fixed slots are inside the live frame.
        let mut value = unsafe { base.add(slot).read() };
        if code
            .cells()
            .iter()
            .any(|cell| cell.source == CellSource::Slot(slot as u32))
        {
            value = Gc::<ClosureCell>::downcast(value).map_or(Value::UNBOUND, |cell| cell.get());
        }
        if !value.is_unbound() {
            dict::setitem(&mut vm.rt, namespace, name, value)?;
        }
    }
    for cell in code.cells() {
        if let CellSource::Closure(index) = cell.source
            && let Some(closure) = closure
            && let Some(contents) =
                Gc::<ClosureCell>::downcast(tuple::item(closure, index as usize))
            && !contents.is_empty()
        {
            dict::setitem(
                &mut vm.rt,
                namespace,
                code.name_at(cell.name),
                contents.get(),
            )?;
        }
    }
    Ok(locals)
}

/// Reports the pending exception as unraisable with a message.
///
/// CPython's `PyErr_FormatUnraisable(message)` (with `context` as the hook's `object`; pass
/// `None` for the plain `PyErr_FormatUnraisable`): takes the pending exception (does nothing
/// when none is pending) and hands it to `sys.unraisablehook` as an `UnraisableHookArgs`
/// (`exc_type`, `exc_value`, `exc_traceback`, `err_msg` = `message`, `object` = `context`).
/// When the hook is missing, `None`, or `sys.__unraisablehook__` itself, or there is no `sys`
/// module, [`write_default_unraisable`] prints it. A hook that raises is reported by the
/// default writer as `Exception ignored in sys.unraisablehook: <repr(hook)>` with the
/// hook's error (the original is dropped, as in CPython). No exception is pending afterwards.
pub fn write_unraisable_message(vm: &mut VmThread, context: Value, message: &str) {
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    report_unraisable_exception(vm, exception, context, message);
}

/// Reports an exception that is no longer pending as unraisable.
///
/// [`write_unraisable_message`] for an `exception` the caller already took (the runtime's
/// unraisable hook, `Rt::set_unraisable_hook`, delivers it this way); an empty `message`
/// means none, as in [`write_unraisable`].
pub fn report_unraisable_exception(
    vm: &mut VmThread,
    exception: Value,
    context: Value,
    message: &str,
) {
    let message = if message.is_empty() {
        Value::NONE
    } else {
        string::from_str(&mut vm.rt, message).unwrap_or_else(|_| {
            vm.rt.clear_exception();
            Value::NONE
        })
    };
    report_unraisable(vm, exception, message, context);
}

/// Hands an unraisable `exception` to `sys.unraisablehook` or the default writer (see
/// [`write_unraisable_message`]); `message` is a str or `None`.
///
/// As CPython's `_PyErr_WriteUnraisableMsg`: a set hook (the default one included) is first
/// announced as the audit event `sys.unraisablehook` with `(hook, args)`; an audit hook that
/// raises turns the report into the default output of the audit error under `Exception
/// ignored in audit hook`.
fn report_unraisable(vm: &mut VmThread, exception: Value, message: Value, context: Value) {
    let Some((hook, is_default)) = unraisable_hook(vm) else {
        write_default_unraisable(vm, exception, message, context);
        return;
    };
    let Ok(args) = hook_args(vm, exception, message, context) else {
        report_hook_failure(vm, "Exception ignored in sys.unraisablehook", hook);
        return;
    };
    if vm.audit("sys.unraisablehook", &[hook, args]).is_err() {
        report_hook_failure(vm, "Exception ignored in audit hook", Value::NONE);
        return;
    }
    if is_default {
        write_default_unraisable(vm, exception, message, context);
        return;
    }
    if call::call_value(vm, hook, &[args], Value::NONE).is_err() {
        report_hook_failure(vm, "Exception ignored in sys.unraisablehook", hook);
    }
}

/// Writes the pending exception (an unraisable hook's or audit hook's own failure) with the
/// default output under `message`.
fn report_hook_failure(vm: &mut VmThread, message: &str, context: Value) {
    let failure = vm.rt.take_exception();
    let failure_message = string::from_str(&mut vm.rt, message).unwrap_or_else(|_| {
        vm.rt.clear_exception();
        Value::NONE
    });
    write_default_unraisable(vm, failure, failure_message, context);
}

/// `sys.unraisablehook` when it is set (not missing or `None`), and whether it is
/// `sys.__unraisablehook__` itself.
fn unraisable_hook(vm: &mut VmThread) -> Option<(Value, bool)> {
    let sys = vm.sys_module();
    if sys.is_none() {
        return None;
    }
    let rt = &mut vm.rt;
    let mut lookup = |name: &'static str| {
        let found = intern::intern_static(rt, name)
            .and_then(|key| attribute::getattr_opt(rt, sys, key))
            .ok()
            .flatten();
        rt.clear_exception();
        found
    };
    let hook = lookup("unraisablehook")?;
    let default = lookup("__unraisablehook__");
    (!hook.is_none()).then_some((hook, Some(hook) == default))
}

/// A `sys.UnraisableHookArgs` for the hook.
fn hook_args(
    vm: &mut VmThread,
    exception: Value,
    message: Value,
    context: Value,
) -> PyResult<Value> {
    let traceback = exception_field(&mut vm.rt, exception, Name::Traceback)?;
    let args = new_object(vm, &UNRAISABLE_HOOK_ARGS_TYPE)?;
    let rt = &vm.rt;
    let exc_type = rt.type_of(exception).value(rt);
    for (index, value) in [
        (U_EXC_TYPE, exc_type),
        (U_EXC_VALUE, exception),
        (U_EXC_TRACEBACK, traceback),
        (U_ERR_MSG, message),
        (U_OBJECT, context),
    ] {
        set_field(rt, args, index, value);
    }
    Ok(args)
}

/// CPython's default `sys.unraisablehook` output on stderr.
///
/// With a `context` object: `<message>: <repr(context)>` (or `Exception ignored in:
/// <repr(context)>` without a message); otherwise `<message>:`; then the exception as
/// [`format_exception`] renders it. `message` is a str or `None`. For the builtins crate's
/// `sys.__unraisablehook__`, which passes the fields of its argument.
pub fn write_default_unraisable(
    vm: &mut VmThread,
    exception: Value,
    message: Value,
    context: Value,
) {
    let mut out = String::new();
    let message = Gc::<Str>::downcast(message).map(|_| text_of(message));
    if !context.is_none() {
        match &message {
            Some(message) => {
                out.push_str(message);
                out.push_str(": ");
            }
            None => out.push_str("Exception ignored in: "),
        }
        if let Ok(text) = repr::repr(&mut vm.rt, context) {
            out.push_str(&text_of(text));
        } else {
            vm.rt.clear_exception();
            out.push_str("<object repr() failed>");
        }
        out.push('\n');
    } else if let Some(message) = &message {
        out.push_str(message);
        out.push_str(":\n");
    }
    out.push_str(&format_unraisable_exception(vm, exception));
    write_to_sys_stderr(vm, &out);
}

/// Writes `text` to `sys.stderr` and flushes it.
///
/// As CPython's default `sys.excepthook` and `sys.unraisablehook` do; to the process's stderr
/// when `sys.stderr` is missing or `None` or the write fails. A pending exception is kept.
pub fn write_to_sys_stderr(vm: &mut VmThread, text: &str) {
    let pending = vm.rt.take_exception();
    let written = (|| -> PyResult<bool> {
        let sys = vm.sys_module();
        if sys.is_none() {
            return Ok(false);
        }
        let key = intern::intern_static(&mut vm.rt, "stderr")?;
        let Some(stream) =
            attribute::getattr_opt(&mut vm.rt, sys, key)?.filter(|stream| !stream.is_none())
        else {
            return Ok(false);
        };
        let value = string::from_str(&mut vm.rt, text)?;
        let key = intern::intern_static(&mut vm.rt, "write")?;
        let write = attribute::getattr(&mut vm.rt, stream, key)?;
        call::call_value(vm, write, &[value], Value::NONE)?;
        let flushed = intern::intern_static(&mut vm.rt, "flush")
            .and_then(|key| attribute::getattr(&mut vm.rt, stream, key))
            .and_then(|flush| call::call_value(vm, flush, &[], Value::NONE));
        if flushed.is_err() {
            vm.rt.clear_exception();
        }
        Ok(true)
    })();
    if !matches!(written, Ok(true)) {
        vm.rt.clear_exception();
        eprint!("{text}");
    }
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
}

/// Reads an exception field through its descriptor.
///
/// Reads `__traceback__`, `__cause__`, `__context__` or `__suppress_context__` of an
/// exception through `BaseException`'s own descriptors, as CPython's C code reads the struct
/// fields (no user `__getattribute__` runs).
pub fn exception_field(rt: &mut Rt, exception: Value, name: Name) -> PyResult<Value> {
    // The common case reads the field directly: same result as BaseException's getter.
    if let Some(value) = exceptions::chain_field(exception, name) {
        return Ok(value);
    }
    let base = rt.ty(BuiltinType::BaseException);
    let Some(descriptor) = Gc::<Str>::exact(rt.name(name)).and_then(|key| mro::lookup(base, key))
    else {
        return Err(rt.raise(Exc::SystemError, "BaseException descriptor missing"));
    };
    let owner = base.value(rt);
    slots::descr_get(rt, descriptor, Some(exception), owner)
}

/// Writes one of those members through `BaseException`'s descriptor.
pub fn set_exception_field(
    rt: &mut Rt,
    exception: Value,
    name: Name,
    value: Value,
) -> PyResult<()> {
    // The common case writes the field directly, with BaseException's setter validation.
    if let Some(result) = exceptions::set_chain_field(rt, exception, name, value) {
        return result;
    }
    let base = rt.ty(BuiltinType::BaseException);
    let Some(descriptor) = Gc::<Str>::exact(rt.name(name)).and_then(|key| mro::lookup(base, key))
    else {
        return Err(rt.raise(Exc::SystemError, "BaseException descriptor missing"));
    };
    slots::descr_set(rt, descriptor, exception, Some(value))
}

/// Text sent to UTF-8 stderr, whose error policy is backslashreplace (`?` for non-str).
fn text_of(value: Value) -> String {
    let Some(text) = Gc::<Str>::downcast(value) else {
        return "?".to_owned();
    };
    let mut output = String::with_capacity(string::len(text));
    for codepoint in string::code_points(text) {
        if let Some(ch) = char::from_u32(codepoint) {
            output.push(ch);
        } else {
            let _ = write!(output, "\\u{codepoint:04x}");
        }
    }
    output
}

/// `str(value)`, or `None` when it raises (the exception is dropped).
fn str_of(rt: &mut Rt, value: Value) -> Option<String> {
    if let Ok(text) = repr::to_str(rt, value) {
        Some(text_of(text))
    } else {
        rt.clear_exception();
        None
    }
}

/// Source files are reread and decoded through the runtime registry for each display.
/// The per-display cache never retains text on the interpreter or code objects.
#[derive(Default)]
struct Sources(HashMap<String, Option<Vec<String>>>);

impl Sources {
    /// Lines `first..=last` of the source of `code` (which `filename` names).
    ///
    /// A `<…>` filename has no file: its lines are the ones registered for `code` with
    /// `linecache` (`-c` commands; CPython's `linecache._getlines_from_code`), if
    /// `linecache` is imported.
    fn lines(
        &mut self,
        vm: &mut VmThread,
        filename: &str,
        code: Value,
        first: u32,
        last: u32,
    ) -> Option<Vec<String>> {
        if filename.starts_with('<') && filename.ends_with('>') {
            let registered = registered_lines(vm, code)?;
            return select_lines(&registered, first, last);
        }
        let file = self.0.entry(filename.to_owned()).or_insert_with(|| {
            let raw = fs::read(filename).ok()?;
            let Ok(decoded) = source::decode(vm, &raw, filename, SourceKind::File { filename })
            else {
                // A broken source codec must not replace the exception being displayed.
                vm.rt.clear_exception();
                return None;
            };
            Some(
                decoded
                    .split('\n')
                    .map(|line| line.trim_end_matches(py_space).to_owned())
                    .collect(),
            )
        });
        select_lines(file.as_ref()?, first, last)
    }
}

/// Lines `first..=last` (1-based) of `file`; `None` when `first` is out of range.
fn select_lines(file: &[String], first: u32, last: u32) -> Option<Vec<String>> {
    let start = usize::try_from(first).ok()?.checked_sub(1)?;
    file.get(start)?;
    Some(
        (first..=last)
            .map(|line| file.get(line as usize - 1).cloned().unwrap_or_default())
            .collect(),
    )
}

/// The lines `linecache` holds for `code` (`linecache._getlines_from_code(code)`), with
/// trailing whitespace removed; `None` when `linecache` is not imported or has none. Errors
/// are dropped.
fn registered_lines(vm: &mut VmThread, code: Value) -> Option<Vec<String>> {
    let modules = Gc::<Dict>::downcast(vm.modules())?;
    let lines = (|| -> PyResult<Option<Vec<String>>> {
        let key = intern::intern_static(&mut vm.rt, "linecache")?;
        let Some(linecache) = dict::lookup(&mut vm.rt, modules, key)? else {
            return Ok(None);
        };
        let key = intern::intern_static(&mut vm.rt, "_getlines_from_code")?;
        let Some(getter) = attribute::getattr_opt(&mut vm.rt, linecache, key)? else {
            return Ok(None);
        };
        let lines = call::call_value(vm, getter, &[code], Value::NONE)?;
        let iterator = container::iter(&mut vm.rt, lines)?;
        let mut collected = Vec::new();
        while let Some(line) = container::next(&mut vm.rt, iterator)? {
            collected.push(text_of(line).trim_end_matches(py_space).to_owned());
        }
        Ok(Some(collected))
    })();
    if let Ok(lines) = lines {
        lines.filter(|lines| !lines.is_empty())
    } else {
        vm.rt.clear_exception();
        None
    }
}

fn py_space(ch: char) -> bool {
    unicode::isspace(u32::from(ch))
}

/// CPython textwrap.dedent uses a common prefix of spaces and tabs, not a visual tab width.
fn dedent(lines: &[String]) -> Vec<String> {
    let mut margin: Option<&str> = None;
    for line in lines {
        let prefix = &line[..line
            .find(|ch| ch != ' ' && ch != '\t')
            .unwrap_or(line.len())];
        if prefix.len() == line.len() {
            continue;
        }
        margin = Some(match margin {
            None => prefix,
            Some(previous) => {
                let common = previous
                    .bytes()
                    .zip(prefix.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                &previous[..common]
            }
        });
    }
    let margin = margin.unwrap_or("");
    lines
        .iter()
        .map(|line| {
            if line.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
                String::new()
            } else {
                line.strip_prefix(margin).unwrap_or(line).to_owned()
            }
        })
        .collect()
}

fn byte_column(text: &str, offset: usize) -> usize {
    String::from_utf8_lossy(&text.as_bytes()[..offset.min(text.len())])
        .chars()
        .count()
}

/// CPython 3.15's `traceback._display_width(text, characters)`: `_wlen` of the first
/// `characters` characters. ASCII counts 1, combining marks and format characters (but the
/// soft hyphen) 0, East Asian wide and fullwidth characters 2, everything else 1; ANSI
/// escape sequences (`\x1b[...X`) count 0 and `\x1a` counts 2.
fn display_width(text: &str, characters: usize) -> usize {
    let end = text
        .char_indices()
        .nth(characters)
        .map_or(text.len(), |(byte, _)| byte);
    let prefix = &text[..end];
    let width: usize = prefix
        .chars()
        .map(|ch| char_width(ch) + usize::from(ch == '\x1a'))
        .sum();
    width.saturating_sub(ansi_escape_length(prefix))
}

/// `traceback._str_width`: the display width of one character.
fn char_width(ch: char) -> usize {
    let cp = u32::from(ch);
    if cp < 128 {
        1
    } else if unicode::combining(cp) != 0
        || (unicode::category(cp) == unicode::Category::Format && ch != '\u{ad}')
    {
        0
    } else if matches!(unicode::east_asian_width(cp), "W" | "F") {
        2
    } else {
        1
    }
}

/// The total length of the non-overlapping matches of `\x1b\[[ -@]*[A-~]` in `text`
/// (`traceback._ANSI_ESCAPE_SEQUENCE`); all of them are ASCII.
fn ansi_escape_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut total = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == 0x1b && bytes.get(at + 1) == Some(&b'[') {
            let mut end = at + 2;
            while end < bytes.len() && (b' '..=b'@').contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() && (b'A'..=b'~').contains(&bytes[end]) {
                total += end + 1 - at;
                at = end + 1;
                continue;
            }
        }
        at += 1;
    }
    total
}

#[derive(Clone, Copy)]
struct Anchor {
    left_line: usize,
    left_column: usize,
    right_line: usize,
    right_column: usize,
}

fn source_position(source: &str, byte: usize) -> (usize, usize) {
    let prefix = &source[..byte.min(source.len())];
    let line = prefix.bytes().filter(|&byte| byte == b'\n').count();
    let column = prefix.rsplit('\n').next().unwrap_or("").chars().count();
    (line, column)
}

fn next_anchor_char(source: &str, mut at: usize, accept: impl Fn(char) -> bool) -> Option<usize> {
    while at < source.len() {
        let ch = source[at..].chars().next()?;
        if matches!(ch, '#' | '\\') {
            at += source[at..].find('\n')? + 1;
        } else if accept(ch) {
            return Some(at);
        } else {
            at += ch.len_utf8();
        }
    }
    None
}

/// Use the same parser as the compiler: parentheses and comments cannot be guessed by scanning.
fn caret_anchor(segment: &str) -> Option<Anchor> {
    let wrapped = format!("(\n{segment}\n)");
    let ast = parse::parse(&wrapped, Mode::Expression).ok()?;
    let Mod::Expression { body } = ast.root() else {
        return None;
    };
    let (left, right) = match ast[body] {
        Expr::BinOp { left, right, .. } => {
            let end = ast.span(left).hi as usize - 2;
            let left = next_anchor_char(segment, end, |ch| !py_space(ch) && ch != ')')?;
            let first = segment[left..].chars().next()?;
            let mut right_end = left + first.len_utf8();
            if let Some(next) = segment
                .get(right_end..)
                .and_then(|tail| tail.chars().next())
                && right_end < ast.span(right).lo as usize - 2
                && !py_space(next)
                && !matches!(next, '\\' | '#')
            {
                right_end += next.len_utf8();
            }
            (left, right_end)
        }
        Expr::Call { func, .. } => {
            let left = next_anchor_char(segment, ast.span(func).hi as usize - 2, |ch| ch == '(')?;
            (left, ast.span(body).hi as usize - 2)
        }
        Expr::Subscript { value, .. } => {
            let left = next_anchor_char(segment, ast.span(value).hi as usize - 2, |ch| ch == '[')?;
            (left, ast.span(body).hi as usize - 2)
        }
        _ => return None,
    };
    let (left_line, left_column) = source_position(segment, left);
    let (right_line, right_column) = source_position(segment, right);
    Some(Anchor {
        left_line,
        left_column,
        right_line,
        right_column,
    })
}

fn trivial_call_statement(ast: &Ast) -> Option<ExprId> {
    let Mod::Module { body } = ast.root() else {
        return None;
    };
    let statement = *ast[body].first()?;
    match ast[statement] {
        Stmt::Return { value: Some(value) } => {
            if let Expr::Call { func, .. } = ast[value]
                && matches!(ast[func], Expr::Name { .. })
            {
                return Some(value);
            }
        }
        Stmt::Assign { targets, value }
            if ast[targets].len() == 1
                && matches!(ast[ast[targets][0]], Expr::Name { .. })
                && matches!(ast[value], Expr::Call { .. }) =>
        {
            return Some(value);
        }
        _ => {}
    }
    None
}

fn show_carets(lines: &[String], start: usize, end: usize, anchor: Option<Anchor>) -> bool {
    let source = lines.join("\n");
    if let Ok(ast) = parse::parse(&source, Mode::Module)
        && let Some(value) = trivial_call_statement(&ast)
    {
        let (first, last) = ast.positions(ast.span(value));
        if first.line == 1
            && last.line as usize == lines.len()
            && first.col as usize == start
            && last.col as usize == end
        {
            return false;
        }
    }
    anchor.is_some()
        || lines[0].chars().take(start).any(|ch| !py_space(ch))
        || lines[lines.len() - 1]
            .chars()
            .skip(end)
            .any(|ch| !py_space(ch))
}

/// Writes the source of `location` in `code`: PEP 657 lines and carets, or with `plain` only
/// its first line, stripped, as CPython's C traceback printer does.
fn render_source(
    vm: &mut VmThread,
    sources: &mut Sources,
    filename: &str,
    code: Value,
    location: Location,
    plain: bool,
    out: &mut String,
) {
    let last_line = if plain {
        location.line
    } else {
        location.end_line.max(location.line)
    };
    let Some(original) = sources.lines(vm, filename, code, location.line, last_line) else {
        return;
    };
    let lines = dedent(&original);
    if lines.iter().all(|line| line.chars().all(py_space)) {
        return;
    }
    if plain || (location.col == 0 && location.end_col == 0) {
        let _ = writeln!(out, "    {}", original[0].trim_matches(py_space));
        return;
    }
    let removed = original[0]
        .chars()
        .count()
        .saturating_sub(lines[0].chars().count());
    let start = byte_column(&original[0], location.col as usize).saturating_sub(removed);
    let end = byte_column(&original[original.len() - 1], location.end_col as usize)
        .saturating_sub(removed);
    let joined = lines.join("\n");
    let segment_start = lines[0]
        .char_indices()
        .nth(start)
        .map_or(lines[0].len(), |(byte, _)| byte);
    let tail = &lines[lines.len() - 1];
    let segment_end = joined.len() - tail.len()
        + tail
            .char_indices()
            .nth(end)
            .map_or(tail.len(), |(byte, _)| byte);
    let anchor = joined
        .get(segment_start..segment_end)
        .and_then(caret_anchor);
    let show = if show_carets(&lines, start, end, anchor) {
        Carets::Visible
    } else {
        Carets::Hidden
    };
    let start_width = display_width(&lines[0], start);
    let end_width = display_width(tail, end);
    let anchor = anchor.map(|mut anchor| {
        if anchor.left_line == 0 {
            anchor.left_column += start;
        }
        if anchor.right_line == 0 {
            anchor.right_column += start;
        }
        anchor.left_column = display_width(&lines[anchor.left_line], anchor.left_column);
        anchor.right_column = display_width(&lines[anchor.right_line], anchor.right_column);
        anchor
    });
    let mut significant = BTreeSet::from([0, lines.len() - 1]);
    if let Some(anchor) = anchor {
        for line in [anchor.left_line, anchor.right_line] {
            significant.extend(line.saturating_sub(1)..=(line + 1).min(lines.len() - 1));
        }
    }
    let mut result = Vec::new();
    let mut previous = None;
    for line in significant {
        if let Some(previous) = previous {
            let gap = line - previous;
            if gap == 2 {
                source_row(
                    &lines,
                    line - 1,
                    start_width,
                    end_width,
                    anchor,
                    show,
                    &mut result,
                );
            } else if gap > 2 {
                result.push(format!("...<{} lines>...", gap - 1));
            }
        }
        source_row(
            &lines,
            line,
            start_width,
            end_width,
            anchor,
            show,
            &mut result,
        );
        previous = Some(line);
    }
    for line in dedent(&result) {
        let _ = writeln!(out, "    {line}");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Carets {
    Hidden,
    Visible,
}

fn source_row(
    lines: &[String],
    line: usize,
    start: usize,
    end: usize,
    anchor: Option<Anchor>,
    show: Carets,
    output: &mut Vec<String>,
) {
    output.push(lines[line].clone());
    if show == Carets::Hidden {
        return;
    }
    let indent = lines[line].chars().take_while(|&ch| py_space(ch)).count();
    let width = if line == lines.len() - 1 {
        end
    } else {
        display_width(&lines[line], lines[line].chars().count())
    };
    let mut carets = String::with_capacity(width);
    for column in 0..width {
        let ch = if column < indent || (line == 0 && column < start) {
            ' '
        } else if let Some(anchor) = anchor {
            if (line > anchor.left_line
                || (line == anchor.left_line && column >= anchor.left_column))
                && (line < anchor.right_line
                    || (line == anchor.right_line && column < anchor.right_column))
            {
                '^'
            } else {
                '~'
            }
        } else {
            '^'
        };
        carets.push(ch);
    }
    output.push(carets);
}

#[derive(Default)]
struct Printer {
    sources: Sources,
    seen: Vec<u128>,
    depth: usize,
    need_close: bool,
    limit: Option<usize>,
    /// CPython's C traceback printer (`PyTraceBack_Print`): source lines without carets.
    plain: bool,
}

impl Printer {
    fn emit(&self, out: &mut String, text: &str, margin: char) {
        for line in text.split_inclusive('\n') {
            if self.depth != 0 {
                out.extend(repeat_n(' ', self.depth * 2));
                out.push(margin);
                out.push(' ');
            }
            out.push_str(line);
        }
    }

    fn chain(&mut self, vm: &mut VmThread, exception: Value, out: &mut String) {
        // A private GC list roots the chain even if a __str__ callback severs its links.
        let Ok(chain) = list::from_slice(&mut vm.rt, &[]) else {
            vm.rt.clear_exception();
            self.one(vm, exception, out);
            return;
        };
        let chain_list = Gc::<List>::exact(chain).expect("private chain list");
        let mut cursor = exception;
        let mut separators = Vec::new();
        loop {
            self.seen.push(cursor.id());
            if list::append(&mut vm.rt, chain_list, cursor).is_err() {
                vm.rt.clear_exception();
                break;
            }
            let cause = exception_field(&mut vm.rt, cursor, Name::Cause).unwrap_or(Value::NONE);
            let context = exception_field(&mut vm.rt, cursor, Name::Context).unwrap_or(Value::NONE);
            let suppress =
                exception_field(&mut vm.rt, cursor, Name::SuppressContext).unwrap_or(Value::FALSE);
            vm.rt.clear_exception();
            if !cause.is_none() && !self.seen.contains(&cause.id()) {
                separators.push(
                    "\nThe above exception was the direct cause of the following exception:\n\n",
                );
                cursor = cause;
            } else if !context.is_none()
                && suppress != Value::TRUE
                && !self.seen.contains(&context.id())
            {
                separators.push(
                    "\nDuring handling of the above exception, another exception occurred:\n\n",
                );
                cursor = context;
            } else {
                break;
            }
        }
        for index in (0..list::len(chain_list)).rev() {
            let key = int::from_i64(&mut vm.rt, index as i64).unwrap_or(Value::NONE);
            if let Ok(exception) = list::getitem(&mut vm.rt, chain_list, key) {
                self.one(vm, exception, out);
            }
            if index != 0 {
                self.emit(out, separators[index - 1], '|');
            }
        }
    }

    fn one(&mut self, vm: &mut VmThread, exception: Value, out: &mut String) {
        let group = mro::is_subtype(
            vm.rt.type_of(exception),
            vm.rt.ty(BuiltinType::BaseExceptionGroup),
        );
        if group && self.depth > 10 {
            self.emit(out, "... (max_group_depth is 10)\n", '|');
            return;
        }
        let top_group = group && self.depth == 0;
        if top_group {
            self.depth = 1;
        }
        let traceback =
            exception_field(&mut vm.rt, exception, Name::Traceback).unwrap_or(Value::NONE);
        vm.rt.clear_exception();
        let mut frames = String::new();
        self.entries(vm, traceback, &mut frames);
        if !frames.is_empty() {
            self.emit(
                out,
                if group {
                    "Exception Group Traceback (most recent call last):\n"
                } else {
                    "Traceback (most recent call last):\n"
                },
                if top_group { '+' } else { '|' },
            );
            self.emit(out, &frames, '|');
        }
        let text = keyword_typo_lines(vm, exception).unwrap_or_else(|| {
            let mut text = String::new();
            let hint = suggestion(vm, exception);
            exception_only(&mut vm.rt, exception, &hint, &mut text);
            text
        });
        self.emit(out, &text, '|');
        if group {
            let children = member(&mut vm.rt, exception, "exceptions");
            if let Some(children) = children.and_then(Gc::<Tuple>::downcast) {
                let count = tuple::len(children);
                let shown = count.min(15);
                self.need_close = false;
                for index in 0..shown + usize::from(count > 15) {
                    let last = index == shown + usize::from(count > 15) - 1;
                    if last {
                        self.need_close = true;
                    }
                    let title = if index == 15 {
                        "...".to_owned()
                    } else {
                        (index + 1).to_string()
                    };
                    out.extend(repeat_n(' ', self.depth * 2));
                    out.push_str(if index == 0 { "+-" } else { "  " });
                    let _ = writeln!(out, "+---------------- {title} ----------------");
                    self.depth += 1;
                    if index < shown {
                        self.chain(vm, tuple::item(children, index), out);
                    } else {
                        let remaining = count - shown;
                        self.emit(
                            out,
                            &format!(
                                "and {remaining} more exception{}\n",
                                if remaining == 1 { "" } else { "s" }
                            ),
                            '|',
                        );
                    }
                    if last && self.need_close {
                        out.extend(repeat_n(' ', self.depth * 2));
                        out.push_str("+------------------------------------\n");
                        self.need_close = false;
                    }
                    self.depth -= 1;
                }
            }
        }
        if top_group {
            self.depth = 0;
        }
    }

    fn entries(&mut self, vm: &mut VmThread, mut entry: Value, out: &mut String) {
        let mut length = 0_usize;
        let mut cursor = entry;
        while is_traceback(vm, cursor) {
            length += 1;
            cursor = field(&vm.rt, cursor, TB_NEXT);
        }
        let skip = self.limit.map_or(0, |limit| length.saturating_sub(limit));
        let mut previous = None;
        let mut count = 0;
        for index in 0..length {
            if index >= skip
                && let Some((function, pc)) = code_and_pc(&vm.rt, entry, TB_FUNCTION, TB_PC)
            {
                let code = function.code();
                let filename = text_of(code.filename());
                let explicit = field(&vm.rt, entry, TB_LINENO);
                let line = if explicit.is_int() {
                    u32::try_from(explicit.as_int()).unwrap_or(0)
                } else {
                    line_at(&code, pc)
                };
                let name = text_of(code.name());
                let current = (filename, line, name);
                if previous.as_ref() != Some(&current) {
                    repeated(out, count);
                    previous = Some(current.clone());
                    count = 0;
                }
                count += 1;
                if count <= 3 {
                    let (filename, line, name) = &current;
                    let display_filename =
                        if filename.starts_with("<stdin-") && filename.ends_with('>') {
                            "<stdin>"
                        } else {
                            filename
                        };
                    let line_text = if *line == 0 {
                        "-1".to_owned()
                    } else {
                        line.to_string()
                    };
                    let _ = writeln!(
                        out,
                        "  File \"{display_filename}\", line {line_text}, in {name}"
                    );
                    let code_value = code.value(&vm.rt);
                    render_source(
                        vm,
                        &mut self.sources,
                        filename,
                        code_value,
                        code.location(pc),
                        self.plain,
                        out,
                    );
                }
            }
            entry = field(&vm.rt, entry, TB_NEXT);
        }
        repeated(out, count);
    }
}

/// Renders the default excepthook, including PEP 657 ranges and nested exception groups.
pub fn format_exception(vm: &mut VmThread, exception: Value) -> String {
    let pending = vm.rt.take_exception();
    let annotated = vm.last_annotated();
    let mut printer = traceback_printer(vm);
    let mut out = String::new();
    printer.chain(vm, exception, &mut out);
    vm.rt.clear_exception();
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
    vm.set_last_annotated(annotated);
    out
}

/// CPython 3.15's default `sys.unraisablehook` rendering of an exception: what the default
/// `sys.excepthook` prints ([`format_exception`]: carets, chained exceptions, notes, group
/// trees, suggestions), as `traceback._print_exception_bltin(exc_value, file)` does.
///
/// While the interpreter finalizes, CPython falls back to its C writer
/// (`write_unraisable_exc_file`): the traceback as `PyTraceBack_Print` prints it (no carets,
/// no chained exceptions), then `module.qualname` (the module omitted for `builtins` and
/// `__main__`, `<unknown>` when it is not a str) and `: str(value)`, even when that is empty
/// (`<exception str() failed>` when it raises); no notes, no group tree.
fn format_unraisable_exception(vm: &mut VmThread, exception: Value) -> String {
    if !vm.is_finalizing() {
        return format_exception(vm, exception);
    }
    let pending = vm.rt.take_exception();
    let annotated = vm.last_annotated();
    let mut printer = traceback_printer(vm);
    printer.plain = true;
    let mut out = String::new();
    let traceback = exception_field(&mut vm.rt, exception, Name::Traceback).unwrap_or(Value::NONE);
    vm.rt.clear_exception();
    let mut frames = String::new();
    printer.entries(vm, traceback, &mut frames);
    if !frames.is_empty() {
        out.push_str("Traceback (most recent call last):\n");
        out.push_str(&frames);
    }
    let class = vm.rt.type_of(exception).value(&vm.rt);
    match member(&mut vm.rt, class, "__module__") {
        Some(module) if Gc::<Str>::downcast(module).is_some() => {
            let module = text_of(module);
            if module != "builtins" && module != "__main__" {
                out.push_str(&module);
                out.push('.');
            }
        }
        _ => out.push_str("<unknown>."),
    }
    match member(&mut vm.rt, class, "__qualname__") {
        Some(name) => out.push_str(&text_of(name)),
        None => {
            let _ = write!(out, "{}", vm.rt.type_name(exception));
        }
    }
    out.push_str(": ");
    out.push_str(
        &str_of(&mut vm.rt, exception).unwrap_or_else(|| "<exception str() failed>".to_owned()),
    );
    out.push('\n');
    vm.rt.clear_exception();
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
    vm.set_last_annotated(annotated);
    out
}

/// A traceback printer honouring `sys.tracebacklimit`.
fn traceback_printer(vm: &mut VmThread) -> Printer {
    let mut printer = Printer::default();
    if let Some(modules) = Gc::<Dict>::downcast(vm.modules())
        && let Ok(key) = intern::intern_static(&mut vm.rt, "sys")
        && let Ok(Some(sys)) = dict::lookup(&mut vm.rt, modules, key)
        && let Some(limit) = member(&mut vm.rt, sys, "tracebacklimit")
        && let Some(limit) = int::to_i64(limit)
    {
        printer.limit = Some(limit.max(0) as usize);
    }
    vm.rt.clear_exception();
    printer
}

fn repeated(out: &mut String, count: usize) {
    if count > 3 {
        let more = count - 3;
        let _ = writeln!(
            out,
            "  [Previous line repeated {more} more time{}]",
            if more == 1 { "" } else { "s" }
        );
    }
}

fn member(rt: &mut Rt, exception: Value, name: &'static str) -> Option<Value> {
    let result =
        intern::intern_static(rt, name).and_then(|key| attribute::getattr_opt(rt, exception, key));
    if let Ok(value) = result {
        value.filter(|value| !value.is_none())
    } else {
        rt.clear_exception();
        None
    }
}

/// The last part of [`format_exception`] alone: the `Type: message` line (with a
/// `SyntaxError`'s location) and `__notes__`, no traceback or chained exceptions.
pub fn format_exception_only(vm: &mut VmThread, exception: Value) -> String {
    let pending = vm.rt.take_exception();
    let mut out = String::new();
    let hint = suggestion(vm, exception);
    exception_only(&mut vm.rt, exception, &hint, &mut out);
    vm.rt.clear_exception();
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
    out
}

/// What CPython 3.15's `TracebackException` makes of an exception's message.
enum Hint {
    /// Text appended to `str(exception)` (empty for none).
    Suffix(String),
    /// Text printed in place of `str(exception)`.
    Message(String),
}

/// An attribute of the `traceback` module (imported on demand).
fn traceback_helper(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let module_name = intern::intern_static(&mut vm.rt, "traceback")?;
    let level = Value::int(0).expect("zero");
    let module = crate::import::import_name(
        vm,
        module_name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        level,
    )?;
    let key = intern::intern_static(&mut vm.rt, name)?;
    attribute::getattr(&mut vm.rt, module, key)
}

/// Calls `traceback.<name>(*args)`; `None` when the result is false or anything fails
/// (the error is dropped).
fn call_helper(vm: &mut VmThread, name: &'static str, args: &[Value]) -> Option<Value> {
    let result = traceback_helper(vm, name).and_then(|helper| {
        let found = call::call_value(vm, helper, args, Value::NONE)?;
        Ok(number::truthy(&mut vm.rt, found)?.then_some(found))
    });
    result.unwrap_or_else(|_| {
        vm.rt.clear_exception();
        None
    })
}

/// `traceback._compute_suggestion_error(exception, exception.__traceback__, wrong)`.
fn suggestion_for(vm: &mut VmThread, exception: Value, wrong: Value) -> Option<Value> {
    let traceback = exception_field(&mut vm.rt, exception, Name::Traceback).unwrap_or_else(|_| {
        vm.rt.clear_exception();
        Value::NONE
    });
    call_helper(
        vm,
        "_compute_suggestion_error",
        &[exception, traceback, wrong],
    )
}

/// `'{text}'`, followed by ` ({ascii(text)})` when `text` is not ASCII.
fn quoted_with_ascii(rt: &mut Rt, prefix: &str, value: Value) -> String {
    let text = text_of(value);
    if text.is_ascii() {
        format!("'{prefix}{text}'")
    } else {
        let escaped = repr::ascii(rt, value).map_or_else(
            |_| {
                rt.clear_exception();
                "?".to_owned()
            },
            text_of,
        );
        format!("'{prefix}{text}' ({escaped})")
    }
}

/// CPython 3.15's `TracebackException` hint for an exception's message (from
/// `TracebackException.__init__`, which the default `sys.excepthook` uses):
///
/// - an `ImportError` with `name_from`: `. Did you mean: 'x'?` (the candidate from
///   `traceback._compute_suggestion_error`; ` ('\xe9')` after a non-ASCII one);
/// - a `ModuleNotFoundError`: for a standard-library module the message is replaced by
///   `_MISSING_STDLIB_MODULE_MESSAGES[name]` or `Standard library module 'x' was not found`;
///   under `-S` the site-initialization hint; an extension module built for another
///   version (`traceback._find_incompatible_extension_module`); else `. Did you mean: 'x'?`;
/// - an `AttributeError` with `name`: the cross-language hint for `obj`
///   (`traceback._get_cross_language_hint`) or `. Did you mean '.x' instead of '.y'?`;
/// - a `NameError` with `name`: `. Did you mean: 'x'?`, then for a standard-library module
///   `. Did you forget to import 'x'?` (` Or did you forget ...` after a suggestion).
///
/// Helpers that fail count as finding nothing (their errors are dropped).
fn suggestion(vm: &mut VmThread, exception: Value) -> Hint {
    let ty = vm.rt.type_of(exception);
    let [import, module_not_found, attribute_error, name_error] = [
        BuiltinType::ImportError,
        BuiltinType::ModuleNotFoundError,
        BuiltinType::AttributeError,
        BuiltinType::NameError,
    ]
    .map(|builtin| mro::is_subtype(ty, vm.rt.ty(builtin)));
    let hint = if import && let Some(wrong) = member(&mut vm.rt, exception, "name_from") {
        Hint::Suffix(
            suggestion_for(vm, exception, wrong).map_or_else(String::new, |found| {
                format!(
                    ". Did you mean: {}?",
                    quoted_with_ascii(&mut vm.rt, "", found)
                )
            }),
        )
    } else if module_not_found {
        module_not_found_hint(vm, exception)
    } else if attribute_error && let Some(wrong) = member(&mut vm.rt, exception, "name") {
        let obj = intern::intern_static(&mut vm.rt, "obj")
            .and_then(|key| attribute::getattr_opt(&mut vm.rt, exception, key))
            .unwrap_or_else(|_| {
                vm.rt.clear_exception();
                None
            });
        let cross = obj.and_then(|obj| call_helper(vm, "_get_cross_language_hint", &[obj, wrong]));
        let text = if let Some(cross) = cross {
            str_of(&mut vm.rt, cross).map_or_else(String::new, |text| format!(". {text}"))
        } else {
            suggestion_for(vm, exception, wrong).map_or_else(String::new, |found| {
                let found = quoted_with_ascii(&mut vm.rt, ".", found);
                let wrong = quoted_with_ascii(&mut vm.rt, ".", wrong);
                format!(". Did you mean {found} instead of {wrong}?")
            })
        };
        Hint::Suffix(text)
    } else if name_error && let Some(wrong) = member(&mut vm.rt, exception, "name") {
        let found = suggestion_for(vm, exception, wrong);
        let mut text = found.map_or_else(String::new, |found| {
            format!(
                ". Did you mean: {}?",
                quoted_with_ascii(&mut vm.rt, "", found)
            )
        });
        if stdlib_module_name(vm, wrong) {
            let wrong = text_of(wrong);
            if found.is_some() {
                let _ = write!(text, " Or did you forget to import '{wrong}'?");
            } else {
                let _ = write!(text, ". Did you forget to import '{wrong}'?");
            }
        }
        Hint::Suffix(text)
    } else {
        Hint::Suffix(String::new())
    };
    vm.rt.clear_exception();
    hint
}

/// The [`suggestion`] branch for a `ModuleNotFoundError`.
fn module_not_found_hint(vm: &mut VmThread, exception: Value) -> Hint {
    let name = member(&mut vm.rt, exception, "name").unwrap_or(Value::NONE);
    if stdlib_module_name(vm, name) {
        let custom = traceback_helper(vm, "_MISSING_STDLIB_MODULE_MESSAGES")
            .and_then(|messages| {
                let key = intern::intern_static(&mut vm.rt, "get")?;
                let get = attribute::getattr(&mut vm.rt, messages, key)?;
                call::call_value(vm, get, &[name], Value::NONE)
            })
            .unwrap_or_else(|_| {
                vm.rt.clear_exception();
                Value::NONE
            });
        if !custom.is_none()
            && let Some(text) = str_of(&mut vm.rt, custom)
        {
            return Hint::Message(text);
        }
        let shown = repr::repr(&mut vm.rt, name).map_or_else(
            |_| {
                vm.rt.clear_exception();
                "?".to_owned()
            },
            text_of,
        );
        return Hint::Message(format!("Standard library module {shown} was not found"));
    }
    if crate::program::flags(vm).no_site {
        return Hint::Suffix(
            ". Site initialization is disabled, did you forget to add the site-packages \
             directory to sys.path or to enable your virtual environment?"
                .to_owned(),
        );
    }
    if let Some(tag) = call_helper(vm, "_find_incompatible_extension_module", &[name]) {
        let tag = str_of(&mut vm.rt, tag).unwrap_or_default();
        return Hint::Suffix(format!(
            ". Although a module with this name was found for a different Python version ({tag})."
        ));
    }
    Hint::Suffix(
        suggestion_for(vm, exception, name).map_or_else(String::new, |found| {
            format!(". Did you mean: '{}'?", text_of(found))
        }),
    )
}

/// The `SyntaxError` lines CPython 3.15 prints when its keyword-typo search may apply (a
/// generic `invalid syntax` or `Perhaps you forgot a comma` message and `_metadata` set):
/// `traceback.TracebackException(type, exc, None).format_exception_only()`, which moves
/// the caret to a misspelt keyword and adds `. Did you mean 'import'?` exactly as CPython's
/// default `sys.excepthook` does. `None` otherwise or when anything fails (the native lines
/// are used).
fn keyword_typo_lines(vm: &mut VmThread, exception: Value) -> Option<String> {
    let ty = vm.rt.type_of(exception);
    if !mro::is_subtype(ty, vm.rt.ty(BuiltinType::SyntaxError)) {
        return None;
    }
    let message = member(&mut vm.rt, exception, "msg")?;
    let message = Gc::<Str>::downcast(message).map(|_| text_of(message))?;
    if message != "invalid syntax" && !message.contains("Perhaps you forgot a comma") {
        return None;
    }
    member(&mut vm.rt, exception, "_metadata")?;
    let lines = (|| -> PyResult<String> {
        let name = intern::intern_static(&mut vm.rt, "traceback")?;
        let level = Value::int(0).expect("zero");
        let module =
            crate::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
        let key = intern::intern_static(&mut vm.rt, "TracebackException")?;
        let class = attribute::getattr(&mut vm.rt, module, key)?;
        let exception_type = vm.rt.type_of(exception).value(&vm.rt);
        let report = call::call_value(
            vm,
            class,
            &[exception_type, exception, Value::NONE],
            Value::NONE,
        )?;
        let key = intern::intern_static(&mut vm.rt, "format_exception_only")?;
        let format = attribute::getattr(&mut vm.rt, report, key)?;
        let parts = call::call_value(vm, format, &[], Value::NONE)?;
        let iterator = container::iter(&mut vm.rt, parts)?;
        let mut text = String::new();
        while let Some(part) = container::next(&mut vm.rt, iterator)? {
            text.push_str(&text_of(part));
        }
        Ok(text)
    })();
    match lines {
        Ok(text) if !text.is_empty() => Some(text),
        _ => {
            vm.rt.clear_exception();
            None
        }
    }
}

/// `name in sys.stdlib_module_names` (false when anything fails).
fn stdlib_module_name(vm: &mut VmThread, name: Value) -> bool {
    let sys = vm.sys_module();
    if sys.is_none() {
        return false;
    }
    let found = intern::intern_static(&mut vm.rt, "stdlib_module_names")
        .and_then(|key| attribute::getattr_opt(&mut vm.rt, sys, key))
        .and_then(|names| match names {
            Some(names) => container::contains(&mut vm.rt, names, name),
            None => Ok(false),
        });
    found.unwrap_or_else(|_| {
        vm.rt.clear_exception();
        false
    })
}

fn exception_only(rt: &mut Rt, exception: Value, hint: &Hint, out: &mut String) {
    let type_name = qualified_type_name(rt, exception);
    if mro::is_subtype(rt.type_of(exception), rt.ty(BuiltinType::SyntaxError)) {
        format_syntax_location(rt, exception, &type_name, out);
    } else {
        let message = match hint {
            Hint::Message(message) => message.clone(),
            Hint::Suffix(suffix) => {
                let mut message =
                    str_of(rt, exception).unwrap_or_else(|| "<exception str() failed>".to_owned());
                message.push_str(suffix);
                message
            }
        };
        if message.is_empty() {
            let _ = writeln!(out, "{type_name}");
        } else {
            let _ = writeln!(out, "{type_name}: {message}");
        }
    }
    format_notes(rt, exception, out);
}

fn syntax_line(rt: &mut Rt, value: Value) -> Option<String> {
    if let Ok(line) = number::index_isize(rt, value, Some(Exc::OverflowError)) {
        Some(line.to_string())
    } else {
        rt.clear_exception();
        None
    }
}

fn format_syntax_location(rt: &mut Rt, exception: Value, type_name: &str, out: &mut String) {
    let message_value = member(rt, exception, "msg");
    let message = match message_value {
        Some(value) => match number::truthy(rt, value) {
            Ok(false) => Some("<no detail available>".to_owned()),
            Ok(true) => str_of(rt, value),
            // CPython 3.15 keeps a message whose truth test raises `TypeError`.
            Err(_) if rt.pending_matches(Exc::TypeError) => {
                rt.clear_exception();
                str_of(rt, value)
            }
            Err(_) => {
                rt.clear_exception();
                None
            }
        },
        None => Some("<no detail available>".to_owned()),
    };
    let filename = member(rt, exception, "filename").and_then(|value| str_of(rt, value));
    let line_value = member(rt, exception, "lineno");
    let line = line_value.and_then(|value| syntax_line(rt, value));
    let end_line_value = member(rt, exception, "end_lineno");
    let end_line = end_line_value.and_then(|value| syntax_line(rt, value));
    if message.is_none()
        || line_value.is_some() && line.is_none()
        || end_line_value.is_some() && end_line.is_none()
    {
        let filename = filename.as_deref().unwrap_or("<string>");
        let _ = writeln!(out, "  File \"{filename}\", line 0");
        let message =
            str_of(rt, exception).unwrap_or_else(|| "<exception str() failed>".to_owned());
        let _ = writeln!(out, "{type_name}: {message}");
        return;
    }
    let message = message.expect("failed conversions handled above");
    let offset_value = member(rt, exception, "offset");
    let offset = offset_value.and_then(int::to_i64);
    let source = if offset_value.is_some() && offset.is_none() {
        None
    } else {
        member(rt, exception, "text")
            .and_then(|value| Gc::<Str>::downcast(value).map(|text| text.to_string()))
    };
    let end_offset = member(rt, exception, "end_offset").and_then(int::to_i64);
    if let Some(line) = &line {
        let filename = filename
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("<string>");
        let _ = writeln!(out, "  File \"{filename}\", line {line}");
    }
    if let Some(source) = source {
        let right = source.trim_end_matches('\n');
        let left = right.trim_start_matches([' ', '\n', '\x0c']);
        let spaces = right.chars().count() - left.chars().count();
        let _ = writeln!(out, "    {left}");
        if let Some(mut offset) = offset {
            let mut end = if line == end_line {
                end_offset.filter(|&end| end != 0).unwrap_or(offset)
            } else {
                right.chars().count() as i64 + 1
            };
            if !source.is_empty() {
                let length = source.chars().count() as i64;
                if offset > length {
                    offset = right.chars().count() as i64 + 1;
                }
                if end > length {
                    end = right.chars().count() as i64 + 1;
                }
            }
            if offset >= end || end < 0 {
                end = offset.saturating_add(1);
            }
            let column = i128::from(offset) - 1 - spaces as i128;
            let end_column = i128::from(end) - 1 - spaces as i128;
            if column >= 0 {
                let start = column as usize;
                let highlighted: String = left
                    .chars()
                    .skip(start)
                    .take(end_column.max(column).saturating_sub(column) as usize)
                    .collect();
                let carets = if highlighted.is_empty() {
                    (end_column - column).max(0) as usize
                } else {
                    display_width(&highlighted, usize::MAX)
                };
                out.push_str("    ");
                out.extend(repeat_n(' ', display_width(left, start)));
                out.extend(repeat_n('^', carets));
                out.push('\n');
            }
        }
    }
    let _ = write!(out, "{type_name}: {message}");
    if line.is_none()
        && let Some(filename) = filename
    {
        let _ = write!(out, " ({filename})");
    }
    out.push('\n');
}

/// CPython reads the actual type qualname, but looks up __module__ on the metaclass.
pub(crate) fn qualified_type_name(rt: &mut Rt, exception: Value) -> String {
    let class = rt.type_of(exception);
    let qualname = text_of(class.qualname.get());
    let value = class.value(rt);
    let module_key = rt.name(Name::Module);
    let module = attribute::getattr_opt(rt, value, module_key)
        .ok()
        .flatten()
        .and_then(Gc::<Str>::downcast)
        .map_or_else(|| "<unknown>".to_owned(), |text| text.to_string());
    rt.clear_exception();
    if matches!(module.as_str(), "builtins" | "__main__") {
        qualname
    } else {
        format!("{module}.{qualname}")
    }
}

fn format_notes(rt: &mut Rt, exception: Value, out: &mut String) {
    let key = rt.name(Name::Notes);
    let Ok(notes) = attribute::getattr_opt(rt, exception, key) else {
        let error = rt.take_exception();
        let rendered = repr::repr(rt, error)
            .ok()
            .map_or_else(|| "<__notes__ repr() failed>".to_owned(), text_of);
        rt.clear_exception();
        let _ = writeln!(out, "Ignored error getting __notes__: {rendered}");
        return;
    };
    let Some(notes) = notes.filter(|value| !value.is_none()) else {
        return;
    };
    let sequence = !rt.has_type_flags(notes, TypeFlags::STR_SUBCLASS)
        && !rt.has_type_flags(notes, TypeFlags::BYTES_SUBCLASS)
        && (rt.type_of(notes).has_flags(TypeFlags::SEQUENCE)
            || rt.has_type_flags(notes, TypeFlags::BYTEARRAY_SUBCLASS));
    if !sequence {
        let rendered = repr::repr(rt, notes)
            .ok()
            .map_or_else(|| "<__notes__ repr() failed>".to_owned(), text_of);
        rt.clear_exception();
        let _ = writeln!(out, "{rendered}");
        return;
    }
    if let Ok(iterator) = container::iter(rt, notes) {
        loop {
            if let Ok(Some(note)) = container::next(rt, iterator) {
                let text = str_of(rt, note).unwrap_or_else(|| "<note str() failed>".to_owned());
                let _ = writeln!(out, "{text}");
            } else {
                rt.clear_exception();
                break;
            }
        }
    } else {
        rt.clear_exception();
    }
}

/// Writes a pending unraisable exception.
///
/// CPython's `PyErr_WriteUnraisable(context)`: [`write_unraisable_message`] without a
/// message, so the default output is `Exception ignored in: <repr(context)>` and the pending
/// exception. Does nothing when no exception is pending.
pub fn write_unraisable(vm: &mut VmThread, context: Value) {
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    report_unraisable(vm, exception, Value::NONE, context);
}
