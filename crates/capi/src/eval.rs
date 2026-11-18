//! The evaluation, compilation and frame functions of the C API (`ceval.h`, `pythonrun.h`,
//! `code.h`, `frameobject.h`, `pyframe.h`) and the `Code` mirror kind.
//!
//! "The current frame" is the innermost Python frame on x2's stack
//! ([`VmThread::python_frames`]): native code (C extensions included) sees its Python caller,
//! as in CPython. Borrowed results (`PyEval_GetGlobals`, …) are pinned on the runtime area's
//! private holder object until the next call replaces them (`docs/contracts/capi.md` §5.1).
//!
//! Code objects cannot be built from CPython bytecode (ADR 0011): `PyCode_NewEmpty` and
//! `PyUnstable_Code_New*` validate their arguments as CPython does, then make the stand-in
//! `types.CodeType(...)` makes ([`vm::code::new_stand_in`]): it reports the given fields and
//! raises `SystemError` when run (ADR 0071). A `PyCodeObject` mirror has CPython's public
//! layout with the fields C reads (`co_flags`, the argument counts, `co_firstlineno`, the name
//! tuples, `co_filename`, `co_name`, `co_qualname`) filled in from the reported attributes.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::mem::{offset_of, size_of};
use core::ptr::{self, null_mut};
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{LazyLock, Mutex, PoisonError};

use abi::{RootRange, Value};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, PyResult, Rt, attribute, bytes, container, int, intern};
use vm::VmThread;
use vm::code::Code;
use vm::function::Function;

use crate::ffi::{Py_ssize_t, PyObject, PyVarObject};
use crate::mirror::{self, KindOps, MirrorKind};
use crate::pins::{PinKey, Role};
use crate::refcnt;

// ---------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------

/// `Py_single_input`.
const PY_SINGLE_INPUT: c_int = 256;
/// `Py_file_input`.
const PY_FILE_INPUT: c_int = 257;
/// `Py_eval_input`.
const PY_EVAL_INPUT: c_int = 258;
/// `Py_func_type_input`.
const PY_FUNC_TYPE_INPUT: c_int = 345;

/// `CO_OPTIMIZED`.
const CO_OPTIMIZED: u32 = 0x1;
/// `CO_VARARGS`.
const CO_VARARGS: c_int = 0x4;
/// `CO_VARKEYWORDS`.
const CO_VARKEYWORDS: c_int = 0x8;

/// `PyCF_MASK`: the `__future__` flags a code object passes on.
const PYCF_MASK: c_int = 0x0002_0000
    | 0x0004_0000
    | 0x0008_0000
    | 0x0010_0000
    | 0x0020_0000
    | 0x0040_0000
    | 0x0080_0000
    | 0x0100_0000;
/// The `PyCF_*` flags `compile()` accepts besides `PYCF_MASK` (`PyCF_COMPILE_MASK`).
const PYCF_COMPILE_MASK: c_int = 0x0200 | 0x0400 | 0x1000 | 0x2000 | 0x4000 | 0x8000;
/// `PyCF_ONLY_AST`.
const PYCF_ONLY_AST: c_int = 0x0400;

/// CPython's message for a bad argument of `PyUnstable_Code_New*`.
const CODE_BAD_CALL: &str = "Objects/codeobject.c:465: bad argument to internal function";
/// CPython's message for globals that are not a dict.
const GLOBALS_BAD_CALL: &str = "Objects/dictobject.c:2698: bad argument to internal function";

/// `PyCompilerFlags`.
#[repr(C)]
pub struct PyCompilerFlags {
    /// The `PyCF_*` and `CO_FUTURE_*` flags.
    pub cf_flags: c_int,
    /// The minor version for `PyCF_ONLY_AST` parsing.
    pub cf_feature_version: c_int,
}

/// Runs `body` with `len` GC-rooted value slots (G1: the slots live in Rust heap memory).
fn rooted<R>(
    vm: &mut VmThread,
    len: usize,
    body: impl FnOnce(&mut VmThread, &mut [Value]) -> PyResult<R>,
) -> PyResult<R> {
    let mut slots = vec![Value::NONE; len];
    let mut range = RootRange::new(slots.as_ptr(), len);
    // SAFETY: `range` stays on this frame, unmoved, until it is unlinked below, and `slots`
    // is never resized while linked.
    unsafe { vm.rt.th.link_roots(&raw mut range) };
    let result = body(vm, &mut slots);
    // SAFETY: linked above.
    unsafe { vm.rt.th.unlink_roots(&raw mut range) };
    result
}

/// The innermost live Python frame's function and stack position.
fn innermost(vm: &VmThread) -> Option<vm::frame::PythonFrame> {
    vm.python_frames().next()
}

/// The frame object of the innermost Python frame, or `None` when no Python code runs.
pub fn current_frame(vm: &mut VmThread) -> PyResult<Option<Value>> {
    let Some(frame) = innermost(vm) else {
        return Ok(None);
    };
    // SAFETY: `python_frames` yields live frames whose PC points into their code.
    unsafe { vm::traceback::live_frame(vm, frame.base, frame.pc) }.map(Some)
}

/// The builtins of the innermost frame, or the interpreter's.
fn current_builtins(vm: &VmThread) -> Value {
    innermost(vm).map_or_else(|| vm.builtins(), |frame| frame.function.builtins())
}

/// The holder the borrowed results of this module are pinned on.
fn holder() -> *mut PyObject {
    // SAFETY: on the interpreter thread after init (exported-function contract).
    unsafe { crate::runtime::state() }.holder
}

/// Pins `value` on the holder under `key` and returns it borrowed.
fn borrowed(rt: &mut Rt, key: PinKey, value: Value) -> *mut PyObject {
    // SAFETY: after init; the holder is a valid headed object.
    unsafe { mirror::borrow_in(rt, holder(), key, value) }
}

/// `getattr(object, name)` for a static attribute name.
fn attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, object, key)
}

/// A `str` from a NUL-terminated C string (UTF-8, invalid bytes replaced).
///
/// # Safety
/// `text` is null or NUL-terminated.
unsafe fn c_str(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    if text.is_null() {
        return Err(rt.raise(Exc::SystemError, "NULL string passed to the C API"));
    }
    // SAFETY: caller contract.
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    string::from_str(rt, &text)
}

/// The code object behind `op`, or `SystemError`.
///
/// # Safety
/// `op` is null or a valid object.
unsafe fn code_arg(rt: &mut Rt, op: *mut PyObject) -> PyResult<Gc<Code>> {
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    Gc::<Code>::downcast(value)
        .ok_or_else(|| rt.raise(Exc::SystemError, "bad argument to internal function"))
}

/// `_PyDict_LoadBuiltinsFromGlobals`: `globals['__builtins__']` (a module's dict for a
/// module), else the current builtins.
fn builtins_from_globals(vm: &mut VmThread, globals: Value) -> PyResult<Value> {
    let Some(namespace) = Gc::<Dict>::downcast(globals) else {
        return Err(vm.rt.raise(Exc::SystemError, GLOBALS_BAD_CALL));
    };
    let key = intern::intern_static(&mut vm.rt, "__builtins__")?;
    match dict::lookup(&mut vm.rt, namespace, key)? {
        Some(builtins) if vm.rt.is_exact(builtins, BuiltinType::Module) => {
            attr(&mut vm.rt, builtins, "__dict__")
        }
        Some(builtins) => Ok(builtins),
        None => Ok(current_builtins(vm)),
    }
}

/// `PyEval_EvalCode`'s work: runs `code` with `globals` and `locals` (`globals` when null).
fn eval_code(vm: &mut VmThread, code: Gc<Code>, globals: Value, locals: Value) -> PyResult<Value> {
    let builtins = builtins_from_globals(vm, globals)?;
    let function = vm::function::new(vm, code, globals, builtins)?;
    vm::call::run_with_locals(vm, function, locals)
}

// ---------------------------------------------------------------------------------------
// The current frame (ceval.h)
// ---------------------------------------------------------------------------------------

/// `PyEval_GetBuiltins`: the builtins dict of the current frame (borrowed).
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetBuiltins() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let builtins = current_builtins(vm);
    borrowed(&mut vm.rt, PinKey::Role(Role::Builtins), builtins)
}

/// `PyEval_GetGlobals`: the globals of the current frame (borrowed), or null without an
/// exception when no Python code runs.
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetGlobals() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let Some(frame) = innermost(vm) else {
        return null_mut();
    };
    borrowed(
        &mut vm.rt,
        PinKey::Role(Role::Globals),
        frame.function.globals(),
    )
}

/// The current frame's `locals()`, or `SystemError("frame does not exist")`.
fn current_locals(vm: &mut VmThread) -> PyResult<Value> {
    let Some(frame) = innermost(vm) else {
        return Err(vm.rt.raise(Exc::SystemError, "frame does not exist"));
    };
    // SAFETY: a live frame from `python_frames`.
    unsafe { vm::traceback::frame_locals(vm, frame.base) }
}

/// `PyEval_GetLocals`: the current frame's `locals()` (borrowed).
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetLocals() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    match current_locals(vm) {
        Ok(locals) => borrowed(&mut vm.rt, PinKey::Role(Role::Locals), locals),
        Err(_) => null_mut(),
    }
}

/// `PyEval_GetFrame`: the current frame object (borrowed), or null without an exception.
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetFrame() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    match current_frame(vm) {
        Ok(Some(frame)) => borrowed(&mut vm.rt, PinKey::Index(0), frame),
        Ok(None) => null_mut(),
        Err(_) => {
            vm.rt.clear_exception();
            null_mut()
        }
    }
}

/// `PyEval_GetFrameBuiltins`: the current frame's builtins (new reference).
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetFrameBuiltins() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let builtins = current_builtins(vm);
    // SAFETY: exported-function contract.
    unsafe { mirror::new_ref(&mut vm.rt, builtins) }
}

/// `PyEval_GetFrameGlobals`: the current frame's globals (new reference), or null without an
/// exception.
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetFrameGlobals() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let Some(frame) = innermost(vm) else {
        return null_mut();
    };
    // SAFETY: exported-function contract.
    unsafe { mirror::new_ref(&mut vm.rt, frame.function.globals()) }
}

/// `PyEval_GetFrameLocals`: the current frame's `locals()` (new reference).
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_GetFrameLocals() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = current_locals(vm);
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// Names `PyEval_GetFuncName` returned, kept for the process (C reads them as borrowed).
static FUNC_NAMES: LazyLock<Mutex<HashMap<String, CString>>> = LazyLock::new(Mutex::default);

/// A process-lifetime C string with the text of `name`.
fn interned_c_name(name: &str) -> *const c_char {
    let mut names = FUNC_NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    names
        .entry(name.to_owned())
        .or_insert_with(|| CString::new(name.replace('\0', "")).unwrap_or_default())
        .as_ptr()
}

/// The name `PyEval_GetFuncName` reports for `func`.
fn func_name(rt: &mut Rt, func: Value) -> PyResult<*const c_char> {
    let mut func = func;
    if rt.is_exact(func, BuiltinType::Method) {
        func = attr(rt, func, "__func__")?;
    }
    if rt.is_exact(func, BuiltinType::Function) || rt.is_exact(func, BuiltinType::BuiltinFunction) {
        let name = attr(rt, func, "__name__")?;
        let text = Gc::<Str>::downcast(name).map_or_else(String::new, |name| name.to_string());
        return Ok(interned_c_name(&text));
    }
    // SAFETY: after init; the type mirror lives as long as the type.
    let ty = unsafe { mirror::ob_type_of(rt, func) }?;
    // SAFETY: a valid type object.
    Ok(unsafe { (*ty).tp_name })
}

/// `PyEval_GetFuncName`: the name of a function, method or builtin, else the type's
/// `tp_name` (borrowed C string).
///
/// # Safety
/// `func` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_GetFuncName(func: *mut PyObject) -> *const c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, func) }.and_then(|func| func_name(rt, func));
    result.unwrap_or_else(|_| {
        rt.clear_exception();
        c"".as_ptr()
    })
}

/// `PyEval_GetFuncDesc`: `"()"` for functions, methods and builtins, else `" object"`.
///
/// # Safety
/// `func` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_GetFuncDesc(func: *mut PyObject) -> *const c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let Ok(func) = (unsafe { mirror::value(rt, func) }) else {
        rt.clear_exception();
        return c" object".as_ptr();
    };
    let callable = [
        BuiltinType::Method,
        BuiltinType::Function,
        BuiltinType::BuiltinFunction,
    ]
    .into_iter()
    .any(|builtin| rt.is_exact(func, builtin));
    if callable {
        c"()".as_ptr()
    } else {
        c" object".as_ptr()
    }
}

/// `PyEval_MergeCompilerFlags`: adds the current frame's `__future__` flags to `cf`; 1 when
/// any flag is set.
///
/// # Safety
/// `cf` points at a `PyCompilerFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_MergeCompilerFlags(cf: *mut PyCompilerFlags) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: caller contract.
    let flags = unsafe { &mut (*cf).cf_flags };
    let mut result = c_int::from(*flags != 0);
    if let Some(frame) = innermost(vm) {
        let inherited = c_int::try_from(frame.function.code().flags()).unwrap_or(0) & PYCF_MASK;
        if inherited != 0 {
            result = 1;
            *flags |= inherited;
        }
    }
    result
}

// ---------------------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------------------

/// `PyEval_EvalCode`: runs a code object with `globals` and `locals` (`globals` when null).
///
/// # Safety
/// The arguments are valid objects (`locals` may be null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_EvalCode(
    co: *mut PyObject,
    globals: *mut PyObject,
    locals: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid objects (caller contract).
        let code = unsafe { code_arg(&mut vm.rt, co) }?;
        // SAFETY: as above.
        let globals = unsafe { mirror::value(&mut vm.rt, globals) }?;
        let locals = if locals.is_null() {
            globals
        } else {
            // SAFETY: as above.
            unsafe { mirror::value(&mut vm.rt, locals) }?
        };
        eval_code(vm, code, globals, locals)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// Reads `count` objects from a C array into `slots`.
///
/// # Safety
/// `items` points at `count` valid objects (or `count` is 0); `stride` steps between them.
unsafe fn read_objects(
    rt: &mut Rt,
    items: *const *mut PyObject,
    count: usize,
    stride: usize,
    slots: &mut [Value],
) -> PyResult<()> {
    for (index, slot) in slots.iter_mut().enumerate().take(count) {
        // SAFETY: caller contract.
        *slot = unsafe { mirror::value(rt, *items.add(index * stride)) }?;
    }
    Ok(())
}

/// `PyEval_EvalCodeEx`: runs a code object as a function with positional and keyword
/// arguments (`kws` holds name/value pairs), defaults, keyword defaults and a closure.
///
/// # Safety
/// The object arguments are valid (the optional ones may be null) and the arrays hold the
/// given numbers of objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_EvalCodeEx(
    co: *mut PyObject,
    globals: *mut PyObject,
    locals: *mut PyObject,
    args: *const *mut PyObject,
    argcount: c_int,
    kws: *const *mut PyObject,
    kwcount: c_int,
    defs: *const *mut PyObject,
    defcount: c_int,
    kwdefs: *mut PyObject,
    closure: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let argcount = usize::try_from(argcount).unwrap_or(0);
    let kwcount = usize::try_from(kwcount).unwrap_or(0);
    let defcount = usize::try_from(defcount).unwrap_or(0);
    let total = argcount + 2 * kwcount + defcount;
    let result = rooted(vm, total, |vm, slots| {
        // SAFETY: valid objects (caller contract).
        let code = unsafe { code_arg(&mut vm.rt, co) }?;
        // SAFETY: as above.
        let globals = unsafe { mirror::value(&mut vm.rt, globals) }?;
        if Gc::<Dict>::downcast(globals).is_none() {
            return Err(vm.rt.raise(Exc::SystemError, GLOBALS_BAD_CALL));
        }
        let locals = if locals.is_null() {
            globals
        } else {
            // SAFETY: as above.
            unsafe { mirror::value(&mut vm.rt, locals) }?
        };
        let (positional, rest) = slots.split_at_mut(argcount);
        let (names, rest) = rest.split_at_mut(kwcount);
        let (values, defaults) = rest.split_at_mut(kwcount);
        // SAFETY: the arrays hold the given numbers of objects (caller contract).
        unsafe {
            read_objects(&mut vm.rt, args, argcount, 1, positional)?;
            read_objects(&mut vm.rt, kws, kwcount, 2, names)?;
            if kwcount != 0 {
                read_objects(&mut vm.rt, kws.add(1), kwcount, 2, values)?;
            }
            read_objects(&mut vm.rt, defs, defcount, 1, defaults)?;
        }
        let defaults = tuple::from_slice(&mut vm.rt, defaults)?;
        let optional = |vm: &mut VmThread, op: *mut PyObject| {
            if op.is_null() {
                Ok(Value::NONE)
            } else {
                // SAFETY: valid objects (caller contract).
                unsafe { mirror::value(&mut vm.rt, op) }
            }
        };
        let kwdefaults = optional(vm, kwdefs)?;
        let closure = optional(vm, closure)?;
        let function_type = vm.rt.ty(BuiltinType::Function).value(&vm.rt);
        let function = vm::call::call_value(
            vm,
            function_type,
            &[
                code.value(&vm.rt),
                globals,
                Value::NONE,
                defaults,
                closure,
                kwdefaults,
            ],
            Value::NONE,
        )?;
        let Some(function) = Gc::<Function>::exact(function) else {
            return Err(vm
                .rt
                .raise(Exc::SystemError, "bad argument to internal function"));
        };
        if code.flags() & CO_OPTIMIZED == 0 {
            return vm::call::run_with_locals(vm, function, locals);
        }
        let mut arguments = positional.to_vec();
        arguments.extend_from_slice(values);
        let kwnames = if kwcount == 0 {
            Value::NONE
        } else {
            tuple::from_slice(&mut vm.rt, names)?
        };
        // The argument values stay rooted in `slots` while the copy is in use.
        vm::call::call_value(vm, function.value(&vm.rt), &arguments, kwnames)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// Runs a frame object made by `PyFrame_New`: its code with its globals and locals.
fn eval_frame(vm: &mut VmThread, frame: Value) -> PyResult<Value> {
    let code = attr(&mut vm.rt, frame, "f_code")?;
    let Some(code) = Gc::<Code>::downcast(code) else {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "bad argument to internal function"));
    };
    let globals = attr(&mut vm.rt, frame, "f_globals")?;
    let locals = attr(&mut vm.rt, frame, "f_locals")?;
    eval_code(vm, code, globals, locals)
}

/// `PyEval_EvalFrame`: runs a frame's code with its globals and locals.
///
/// # Safety
/// `f` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_EvalFrame(f: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyEval_EvalFrameEx(f, 0) }
}

/// `PyEval_EvalFrameEx`: runs a frame's code; with `throwflag`, raises the pending exception
/// at its start instead (returns null).
///
/// # Safety
/// `f` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_EvalFrameEx(f: *mut PyObject, throwflag: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if throwflag != 0 && vm.rt.is_pending() {
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(&mut vm.rt, f) }.and_then(|frame| eval_frame(vm, frame));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

// ---------------------------------------------------------------------------------------
// Compilation and running source (pythonrun.h)
// ---------------------------------------------------------------------------------------

/// `compile()`'s mode for a `Py_*_input` start symbol.
fn mode_of(rt: &mut Rt, start: c_int) -> PyResult<&'static str> {
    match start {
        PY_SINGLE_INPUT => Ok("single"),
        PY_FILE_INPUT => Ok("exec"),
        PY_EVAL_INPUT => Ok("eval"),
        PY_FUNC_TYPE_INPUT => Ok("func_type"),
        _ => Err(rt.raise(Exc::ValueError, "invalid start argument")),
    }
}

/// Compiles `source` (`bytes`, so a coding cookie applies) as `compile()` does, without
/// inheriting the caller's `__future__` flags.
fn compile_value(
    vm: &mut VmThread,
    source: Value,
    filename: Value,
    start: c_int,
    flags: c_int,
    optimize: c_int,
) -> PyResult<Value> {
    let mode = mode_of(&mut vm.rt, start)?;
    let mode = string::from_str(&mut vm.rt, mode)?;
    let builtins = vm.builtins();
    let Some(namespace) = Gc::<Dict>::downcast(builtins) else {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "the builtins are not installed"));
    };
    let key = intern::intern_static(&mut vm.rt, "compile")?;
    let Some(compile) = dict::lookup(&mut vm.rt, namespace, key)? else {
        return Err(vm.rt.raise(Exc::SystemError, "builtins.compile is missing"));
    };
    let flags = flags & (PYCF_MASK | PYCF_COMPILE_MASK);
    let args = [
        source,
        filename,
        mode,
        Value::int(i64::from(flags)).unwrap_or(Value::NONE),
        Value::TRUE,
        Value::int(i64::from(optimize)).unwrap_or(Value::NONE),
    ];
    vm::call::call_value(vm, compile, &args, Value::NONE)
}

/// The `cf_flags` of an optional `PyCompilerFlags`.
///
/// # Safety
/// `flags` is null or points at a `PyCompilerFlags`.
const unsafe fn flags_of(flags: *const PyCompilerFlags) -> c_int {
    if flags.is_null() {
        0
    } else {
        // SAFETY: caller contract.
        unsafe { (*flags).cf_flags }
    }
}

/// Compiles a C string with a filename object.
///
/// # Safety
/// `text` is NUL-terminated; `flags` is null or valid.
unsafe fn compile_c(
    vm: &mut VmThread,
    text: *const c_char,
    filename: Value,
    start: c_int,
    flags: *const PyCompilerFlags,
    optimize: c_int,
) -> PyResult<Value> {
    if text.is_null() {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "NULL string passed to the C API"));
    }
    // SAFETY: caller contract.
    let data = unsafe { CStr::from_ptr(text) }.to_bytes();
    let source = bytes::from_bytes(&mut vm.rt, data)?;
    // SAFETY: caller contract.
    let flags = unsafe { flags_of(flags) };
    compile_value(vm, source, filename, start, flags, optimize)
}

/// `Py_CompileStringObject`: compiles `str` as `compile(str, filename, mode)` would.
///
/// # Safety
/// `str` is NUL-terminated; `filename` is a valid object; `flags` is null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_CompileStringObject(
    str: *const c_char,
    filename: *mut PyObject,
    start: c_int,
    flags: *mut PyCompilerFlags,
    optimize: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid object (caller contract).
        let filename = unsafe { mirror::value(&mut vm.rt, filename) }?;
        // SAFETY: caller contract.
        unsafe { compile_c(vm, str, filename, start, flags, optimize) }
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `Py_CompileStringExFlags`: `Py_CompileStringObject` with a C-string filename.
///
/// # Safety
/// `str` and `filename` are NUL-terminated; `flags` is null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_CompileStringExFlags(
    str: *const c_char,
    filename: *const c_char,
    start: c_int,
    flags: *mut PyCompilerFlags,
    optimize: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: caller contract.
        let filename = unsafe { c_str(&mut vm.rt, filename) }?;
        // SAFETY: caller contract.
        unsafe { compile_c(vm, str, filename, start, flags, optimize) }
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `Py_CompileStringFlags`: `Py_CompileStringExFlags` with the default optimization level.
///
/// # Safety
/// As for `Py_CompileStringExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_CompileStringFlags(
    str: *const c_char,
    filename: *const c_char,
    start: c_int,
    flags: *mut PyCompilerFlags,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { Py_CompileStringExFlags(str, filename, start, flags, -1) }
}

/// `Py_CompileString`: `Py_CompileStringExFlags` without flags.
///
/// # Safety
/// `str` and `filename` are NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_CompileString(
    str: *const c_char,
    filename: *const c_char,
    start: c_int,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { Py_CompileStringExFlags(str, filename, start, null_mut(), -1) }
}

/// Runs a compiled module, statement or expression as `PyRun_*` does: `globals` gets
/// `__builtins__` when it lacks it.
fn run_code(vm: &mut VmThread, code: Value, globals: Value, locals: Value) -> PyResult<Value> {
    let Some(namespace) = Gc::<Dict>::downcast(globals) else {
        return Err(vm.rt.raise(Exc::SystemError, GLOBALS_BAD_CALL));
    };
    let key = intern::intern_static(&mut vm.rt, "__builtins__")?;
    if !dict::contains(&mut vm.rt, namespace, key)? {
        let builtins = vm.builtins();
        dict::setitem(&mut vm.rt, namespace, key, builtins)?;
    }
    let Some(code) = Gc::<Code>::downcast(code) else {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "bad argument to internal function"));
    };
    eval_code(vm, code, globals, locals)
}

/// Compiles and runs C source text as `PyRun_StringFlags` does.
///
/// # Safety
/// `text` is NUL-terminated; the objects are valid; `flags` is null or valid.
unsafe fn run_string(
    vm: &mut VmThread,
    text: *const c_char,
    start: c_int,
    globals: *mut PyObject,
    locals: *mut PyObject,
    flags: *const PyCompilerFlags,
) -> PyResult<Value> {
    // SAFETY: valid objects (caller contract).
    let globals = unsafe { mirror::value(&mut vm.rt, globals) }?;
    let locals = if locals.is_null() {
        globals
    } else {
        // SAFETY: as above.
        unsafe { mirror::value(&mut vm.rt, locals) }?
    };
    let filename = string::from_str(&mut vm.rt, "<string>")?;
    // SAFETY: caller contract; a run never asks for an AST.
    let flags = unsafe { flags_of(flags) } & !PYCF_ONLY_AST;
    let flags = PyCompilerFlags {
        cf_flags: flags,
        cf_feature_version: 0,
    };
    // SAFETY: caller contract.
    let code = unsafe { compile_c(vm, text, filename, start, &raw const flags, -1) }?;
    run_code(vm, code, globals, locals)
}

/// `PyRun_StringFlags`: compiles and runs `str` with `globals` and `locals`.
///
/// # Safety
/// `str` is NUL-terminated; `globals` is a dict; `locals` is a mapping; `flags` is null or
/// valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_StringFlags(
    str: *const c_char,
    start: c_int,
    globals: *mut PyObject,
    locals: *mut PyObject,
    flags: *mut PyCompilerFlags,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: caller contract.
    let result = unsafe { run_string(vm, str, start, globals, locals, flags) };
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyRun_String`: `PyRun_StringFlags` without flags.
///
/// # Safety
/// As for `PyRun_StringFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_String(
    str: *const c_char,
    start: c_int,
    globals: *mut PyObject,
    locals: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_StringFlags(str, start, globals, locals, null_mut()) }
}

/// The dict of `__main__` (`PyImport_AddModule("__main__")`).
fn main_dict(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "__main__")?;
    let module = match Gc::<Dict>::downcast(vm.modules()) {
        Some(modules) => dict::lookup(&mut vm.rt, modules, name)?,
        None => None,
    };
    let module = if let Some(module) = module {
        module
    } else {
        let level = Value::int(0).unwrap_or(Value::NONE);
        vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?
    };
    attr(&mut vm.rt, module, "__dict__")
}

/// Prints the pending exception (`PyErr_Print`) and returns -1, or 0 on success.
fn report(vm: &mut VmThread, result: PyResult<Value>) -> c_int {
    if result.is_ok() {
        return 0;
    }
    vm::program::print_pending_error(vm);
    -1
}

/// `PyRun_SimpleStringFlags`: runs `command` in `__main__`; on an exception prints it and
/// returns -1.
///
/// # Safety
/// `command` is NUL-terminated; `flags` is null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_SimpleStringFlags(
    command: *const c_char,
    flags: *mut PyCompilerFlags,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        let namespace = main_dict(vm)?;
        // SAFETY: the namespace object is held in this frame; caller contract for the rest.
        unsafe {
            let op = mirror::try_new_ref(&mut vm.rt, namespace)?;
            let result = run_string(vm, command, PY_FILE_INPUT, op, op, flags);
            refcnt::decref(op);
            result
        }
    })();
    report(vm, result)
}

/// `PyRun_SimpleString`: `PyRun_SimpleStringFlags` without flags.
///
/// # Safety
/// `command` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_SimpleString(command: *const c_char) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_SimpleStringFlags(command, null_mut()) }
}

/// The rest of the C stream `fp`, closing it when `closeit` is non-zero.
///
/// # Safety
/// `fp` is a readable `FILE`.
unsafe fn read_file(rt: &mut Rt, fp: *mut libc::FILE, closeit: c_int) -> PyResult<Vec<u8>> {
    let mut data = Vec::new();
    let mut chunk = [0_u8; 8192];
    let failed = loop {
        // SAFETY: `chunk` is writable; `fp` is readable (caller contract).
        let read = unsafe { libc::fread(chunk.as_mut_ptr().cast(), 1, chunk.len(), fp) };
        data.extend_from_slice(&chunk[..read]);
        if read < chunk.len() {
            // SAFETY: as above.
            break unsafe { libc::ferror(fp) } != 0;
        }
    };
    if closeit != 0 {
        // SAFETY: the caller hands the stream over.
        unsafe { libc::fclose(fp) };
    }
    if failed {
        let error = std::io::Error::last_os_error();
        return Err(rt.raise(Exc::OSError, error.to_string()));
    }
    Ok(data)
}

/// Compiles and runs the rest of a C stream.
///
/// # Safety
/// `fp` is readable; `filename` is NUL-terminated; `flags` is null or valid.
unsafe fn run_file(
    vm: &mut VmThread,
    fp: *mut libc::FILE,
    filename: *const c_char,
    start: c_int,
    globals: Value,
    locals: Value,
    closeit: c_int,
    flags: *const PyCompilerFlags,
) -> PyResult<Value> {
    // SAFETY: caller contract.
    let data = unsafe { read_file(&mut vm.rt, fp, closeit) }?;
    // SAFETY: caller contract.
    let filename = unsafe { c_str(&mut vm.rt, filename) }?;
    let source = bytes::from_bytes(&mut vm.rt, &data)?;
    // SAFETY: caller contract.
    let flags = unsafe { flags_of(flags) } & !PYCF_ONLY_AST;
    let code = compile_value(vm, source, filename, start, flags, -1)?;
    run_code(vm, code, globals, locals)
}

/// `PyRun_FileExFlags`: compiles and runs the rest of `fp` with `globals` and `locals`.
///
/// # Safety
/// `fp` is readable; `filename` is NUL-terminated; the objects are valid; `flags` is null or
/// valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_FileExFlags(
    fp: *mut libc::FILE,
    filename: *const c_char,
    start: c_int,
    globals: *mut PyObject,
    locals: *mut PyObject,
    closeit: c_int,
    flags: *mut PyCompilerFlags,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid objects (caller contract).
        let globals = unsafe { mirror::value(&mut vm.rt, globals) }?;
        let locals = if locals.is_null() {
            globals
        } else {
            // SAFETY: as above.
            unsafe { mirror::value(&mut vm.rt, locals) }?
        };
        // SAFETY: caller contract.
        unsafe { run_file(vm, fp, filename, start, globals, locals, closeit, flags) }
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyRun_File`: `PyRun_FileExFlags` without closing or flags.
///
/// # Safety
/// As for `PyRun_FileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_File(
    fp: *mut libc::FILE,
    p: *const c_char,
    s: c_int,
    g: *mut PyObject,
    l: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_FileExFlags(fp, p, s, g, l, 0, null_mut()) }
}

/// `PyRun_FileEx`: `PyRun_FileExFlags` without flags.
///
/// # Safety
/// As for `PyRun_FileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_FileEx(
    fp: *mut libc::FILE,
    p: *const c_char,
    s: c_int,
    g: *mut PyObject,
    l: *mut PyObject,
    c: c_int,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_FileExFlags(fp, p, s, g, l, c, null_mut()) }
}

/// `PyRun_FileFlags`: `PyRun_FileExFlags` without closing.
///
/// # Safety
/// As for `PyRun_FileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_FileFlags(
    fp: *mut libc::FILE,
    p: *const c_char,
    s: c_int,
    g: *mut PyObject,
    l: *mut PyObject,
    flags: *mut PyCompilerFlags,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_FileExFlags(fp, p, s, g, l, 0, flags) }
}

/// `PyRun_SimpleFileExFlags`: runs the rest of `fp` in `__main__` (with `__file__` set
/// meanwhile when it is not); on an exception prints it and returns -1.
///
/// # Safety
/// `fp` is readable; `filename` is NUL-terminated; `flags` is null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_SimpleFileExFlags(
    fp: *mut libc::FILE,
    filename: *const c_char,
    closeit: c_int,
    flags: *mut PyCompilerFlags,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let mut set_file_name = None;
    let result = (|| {
        let globals = main_dict(vm)?;
        let Some(namespace) = Gc::<Dict>::downcast(globals) else {
            return Err(vm.rt.raise(Exc::SystemError, GLOBALS_BAD_CALL));
        };
        let file_key = intern::intern_static(&mut vm.rt, "__file__")?;
        if !dict::contains(&mut vm.rt, namespace, file_key)? {
            // SAFETY: caller contract.
            let name = unsafe { c_str(&mut vm.rt, filename) }?;
            dict::setitem(&mut vm.rt, namespace, file_key, name)?;
            let cached_key = intern::intern_static(&mut vm.rt, "__cached__")?;
            dict::setitem(&mut vm.rt, namespace, cached_key, Value::NONE)?;
            set_file_name = Some(namespace);
        }
        // SAFETY: caller contract.
        unsafe {
            run_file(
                vm,
                fp,
                filename,
                PY_FILE_INPUT,
                globals,
                globals,
                closeit,
                flags,
            )
        }
    })();
    let status = report(vm, result);
    if let Some(namespace) = set_file_name {
        for name in ["__file__", "__cached__"] {
            let removed = intern::intern_static(&mut vm.rt, name)
                .and_then(|key| dict::delitem(&mut vm.rt, namespace, key));
            if removed.is_err() {
                vm.rt.clear_exception();
            }
        }
    }
    status
}

/// `PyRun_SimpleFile`: `PyRun_SimpleFileExFlags` without closing or flags.
///
/// # Safety
/// As for `PyRun_SimpleFileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_SimpleFile(f: *mut libc::FILE, p: *const c_char) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_SimpleFileExFlags(f, p, 0, null_mut()) }
}

/// `PyRun_SimpleFileEx`: `PyRun_SimpleFileExFlags` without flags.
///
/// # Safety
/// As for `PyRun_SimpleFileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_SimpleFileEx(
    f: *mut libc::FILE,
    p: *const c_char,
    c: c_int,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_SimpleFileExFlags(f, p, c, null_mut()) }
}

/// `PyRun_AnyFileExFlags`: `PyRun_SimpleFileExFlags` (x2 reads interactive streams to their
/// end as well; ADR 0071).
///
/// # Safety
/// As for `PyRun_SimpleFileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_AnyFileExFlags(
    fp: *mut libc::FILE,
    filename: *const c_char,
    closeit: c_int,
    flags: *mut PyCompilerFlags,
) -> c_int {
    let filename = if filename.is_null() {
        c"???".as_ptr()
    } else {
        filename
    };
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_SimpleFileExFlags(fp, filename, closeit, flags) }
}

/// `PyRun_AnyFile`: `PyRun_AnyFileExFlags` without closing or flags.
///
/// # Safety
/// As for `PyRun_SimpleFileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_AnyFile(fp: *mut libc::FILE, name: *const c_char) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_AnyFileExFlags(fp, name, 0, null_mut()) }
}

/// `PyRun_AnyFileEx`: `PyRun_AnyFileExFlags` without flags.
///
/// # Safety
/// As for `PyRun_SimpleFileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_AnyFileEx(
    fp: *mut libc::FILE,
    name: *const c_char,
    closeit: c_int,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_AnyFileExFlags(fp, name, closeit, null_mut()) }
}

/// `PyRun_AnyFileFlags`: `PyRun_AnyFileExFlags` without closing.
///
/// # Safety
/// As for `PyRun_SimpleFileExFlags`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyRun_AnyFileFlags(
    fp: *mut libc::FILE,
    name: *const c_char,
    flags: *mut PyCompilerFlags,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyRun_AnyFileExFlags(fp, name, 0, flags) }
}

// ---------------------------------------------------------------------------------------
// Code objects
// ---------------------------------------------------------------------------------------

/// A stand-in code object ([`vm::code::new_stand_in`]) reporting the 18 `types.CodeType`
/// fields `fields` (constructor order); the shared constructor of C-made and Python-made code
/// objects without x2 bytecode.
fn stand_in(vm: &mut VmThread, mut fields: [Value; 18]) -> PyResult<Value> {
    let int_at = |fields: &[Value; 18], index: usize| int::to_i64(fields[index]).unwrap_or(0);
    let unsigned = |value: i64| u32::try_from(value).unwrap_or(0);
    if int_at(&fields, 4) == 0 {
        fields[4] = Value::int(1).unwrap_or(Value::NONE);
    }
    let spec_fields = tuple::from_slice(&mut vm.rt, &fields)?;
    let spec = vm::code::StandIn {
        argcount: unsigned(int_at(&fields, 0)),
        posonly: unsigned(int_at(&fields, 1)),
        kwonly: unsigned(int_at(&fields, 2)),
        flags: unsigned(int_at(&fields, 5)),
        first_line: int_at(&fields, 13),
        filename: fields[10],
        name: fields[11],
        qualname: fields[12],
        fields: spec_fields,
    };
    let code = vm::code::new_stand_in(vm, &spec)?;
    Ok(code.value(&vm.rt))
}

/// A Python int for a C int field.
fn small(value: c_int) -> Value {
    Value::int(i64::from(value)).unwrap_or(Value::NONE)
}

/// `PyCode_NewEmpty`: an empty function code object named `funcname` in `filename` at
/// `firstlineno` (new reference).
///
/// # Safety
/// `filename` and `funcname` are NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_NewEmpty(
    filename: *const c_char,
    funcname: *const c_char,
    firstlineno: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: caller contract.
        let filename = unsafe { c_str(&mut vm.rt, filename) }?;
        // SAFETY: caller contract.
        let name = unsafe { c_str(&mut vm.rt, funcname) }?;
        let empty_bytes = bytes::from_bytes(&mut vm.rt, &[])?;
        let empty_tuple = vm.rt.consts.empty_tuple;
        let fields = [
            small(0),
            small(0),
            small(0),
            small(0),
            small(1),
            small(0),
            empty_bytes,
            empty_tuple,
            empty_tuple,
            empty_tuple,
            filename,
            name,
            name,
            small(firstlineno),
            empty_bytes,
            empty_bytes,
            empty_tuple,
            empty_tuple,
        ];
        stand_in(vm, fields)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// The values of optional object arguments (`None` for null).
///
/// # Safety
/// Each pointer is null or a valid object.
unsafe fn optional_values<const N: usize>(
    rt: &mut Rt,
    objects: [*mut PyObject; N],
) -> PyResult<[Option<Value>; N]> {
    let mut values = [None; N];
    for (slot, op) in values.iter_mut().zip(objects) {
        if !op.is_null() {
            // SAFETY: caller contract.
            *slot = Some(unsafe { mirror::value(rt, op) }?);
        }
    }
    Ok(values)
}

/// `SystemError("non-string found in code slot")` unless every item of `names` is a `str`
/// (CPython's `intern_strings`).
fn check_names(rt: &mut Rt, names: Gc<Tuple>) -> PyResult<()> {
    if tuple::as_slice(&names)
        .iter()
        .all(|&item| Gc::<Str>::downcast(item).is_some())
    {
        Ok(())
    } else {
        Err(rt.raise(Exc::SystemError, "non-string found in code slot"))
    }
}

/// `PyUnstable_Code_NewWithPosOnlyArgs`: a code object with the given signature, names and
/// first line (new reference); CPython's validation, then a stand-in that reports the given
/// fields and raises `SystemError` when run (ADR 0071).
///
/// # Safety
/// The object arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Code_NewWithPosOnlyArgs(
    argcount: c_int,
    posonlyargcount: c_int,
    kwonlyargcount: c_int,
    nlocals: c_int,
    stacksize: c_int,
    flags: c_int,
    code: *mut PyObject,
    consts: *mut PyObject,
    names: *mut PyObject,
    varnames: *mut PyObject,
    freevars: *mut PyObject,
    cellvars: *mut PyObject,
    filename: *mut PyObject,
    name: *mut PyObject,
    qualname: *mut PyObject,
    firstlineno: c_int,
    linetable: *mut PyObject,
    exceptiontable: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        let rt = &mut vm.rt;
        let is = |rt: &Rt, value: Option<Value>, builtin: BuiltinType| {
            value.is_some_and(|value| objects::mro::is_subtype(rt.type_of(value), rt.ty(builtin)))
        };
        // SAFETY: null or valid objects (caller contract).
        let [
            code,
            consts,
            names,
            varnames,
            freevars,
            cellvars,
            filename,
            name,
            qualname,
            linetable,
            exceptiontable,
        ] = unsafe {
            optional_values(
                rt,
                [
                    code,
                    consts,
                    names,
                    varnames,
                    freevars,
                    cellvars,
                    filename,
                    name,
                    qualname,
                    linetable,
                    exceptiontable,
                ],
            )
        }?;
        let bad = argcount < posonlyargcount
            || posonlyargcount < 0
            || kwonlyargcount < 0
            || nlocals < 0
            || stacksize < 0
            || flags < 0
            || !is(rt, code, BuiltinType::Bytes)
            || [consts, names, varnames, freevars, cellvars]
                .into_iter()
                .any(|value| !is(rt, value, BuiltinType::Tuple))
            || [filename, name, qualname]
                .into_iter()
                .any(|value| !is(rt, value, BuiltinType::Str))
            || [linetable, exceptiontable]
                .into_iter()
                .any(|value| !is(rt, value, BuiltinType::Bytes));
        if bad {
            return Err(rt.raise(Exc::SystemError, CODE_BAD_CALL));
        }
        let tuple_of = |value: Option<Value>| value.and_then(Gc::<Tuple>::downcast).ok_or(());
        let (Ok(names_tuple), Ok(varnames_tuple), Ok(freevars_tuple), Ok(cellvars_tuple)) = (
            tuple_of(names),
            tuple_of(varnames),
            tuple_of(freevars),
            tuple_of(cellvars),
        ) else {
            return Err(rt.raise(Exc::SystemError, CODE_BAD_CALL));
        };
        for tuple in [names_tuple, varnames_tuple, freevars_tuple, cellvars_tuple] {
            check_names(rt, tuple)?;
        }
        if code
            .and_then(bytes::len)
            .is_some_and(|length| length % 2 != 0)
        {
            return Err(rt.raise(Exc::ValueError, "code: co_code is malformed"));
        }
        let local_count = tuple::len(varnames_tuple);
        let total_args = i64::from(argcount)
            + i64::from(kwonlyargcount)
            + i64::from(flags & CO_VARARGS != 0)
            + i64::from(flags & CO_VARKEYWORDS != 0);
        if i64::try_from(local_count).unwrap_or(i64::MAX) < total_args {
            return Err(rt.raise(Exc::ValueError, "code: co_varnames is too small"));
        }
        if usize::try_from(nlocals) != Ok(local_count) {
            return Err(rt.raise(Exc::ValueError, "code: co_nlocals != len(co_varnames)"));
        }
        let none = Value::NONE;
        let fields = [
            small(argcount),
            small(posonlyargcount),
            small(kwonlyargcount),
            small(nlocals),
            small(stacksize),
            small(flags),
            code.unwrap_or(none),
            consts.unwrap_or(none),
            names.unwrap_or(none),
            varnames.unwrap_or(none),
            filename.unwrap_or(none),
            name.unwrap_or(none),
            qualname.unwrap_or(none),
            small(firstlineno),
            linetable.unwrap_or(none),
            exceptiontable.unwrap_or(none),
            freevars.unwrap_or(none),
            cellvars.unwrap_or(none),
        ];
        stand_in(vm, fields)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyUnstable_Code_New`: `PyUnstable_Code_NewWithPosOnlyArgs` without positional-only
/// parameters.
///
/// # Safety
/// As for `PyUnstable_Code_NewWithPosOnlyArgs`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Code_New(
    argcount: c_int,
    kwonlyargcount: c_int,
    nlocals: c_int,
    stacksize: c_int,
    flags: c_int,
    code: *mut PyObject,
    consts: *mut PyObject,
    names: *mut PyObject,
    varnames: *mut PyObject,
    freevars: *mut PyObject,
    cellvars: *mut PyObject,
    filename: *mut PyObject,
    name: *mut PyObject,
    qualname: *mut PyObject,
    firstlineno: c_int,
    linetable: *mut PyObject,
    exceptiontable: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe {
        PyUnstable_Code_NewWithPosOnlyArgs(
            argcount,
            0,
            kwonlyargcount,
            nlocals,
            stacksize,
            flags,
            code,
            consts,
            names,
            varnames,
            freevars,
            cellvars,
            filename,
            name,
            qualname,
            firstlineno,
            linetable,
            exceptiontable,
        )
    }
}

/// The source location of the instruction at byte offset `addrq`, or `None` past the end.
fn location_at(code: Gc<Code>, addrq: c_int) -> Option<(i64, i64, i64, i64)> {
    let pc = u32::try_from(addrq / 2).ok()?;
    if pc as usize >= code.canon().len() {
        return None;
    }
    let location = code.location(pc);
    if location.line == 0 {
        return Some((-1, -1, -1, -1));
    }
    Some((
        i64::from(location.line),
        i64::from(location.col),
        i64::from(location.end_line),
        i64::from(location.end_col),
    ))
}

/// `co_firstlineno` as the code reports it (a stand-in keeps a negative line).
fn first_line(rt: &mut Rt, code: Gc<Code>) -> i64 {
    let value = code.value(rt);
    int_attr(rt, value, "co_firstlineno").unwrap_or_else(|_| {
        rt.clear_exception();
        i64::from(code.first_line())
    })
}

/// `PyCode_Addr2Line`: the line of the instruction at byte offset `addr` (`co_firstlineno`
/// for a negative offset, -1 when unknown).
///
/// # Safety
/// `co` is a valid code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_Addr2Line(co: *mut PyObject, addr: c_int) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let Ok(code) = (unsafe { code_arg(rt, co) }) else {
        rt.clear_exception();
        return -1;
    };
    if addr < 0 {
        return c_int::try_from(first_line(rt, code)).unwrap_or(c_int::MAX);
    }
    location_at(code, addr).map_or(-1, |(line, ..)| c_int::try_from(line).unwrap_or(-1))
}

/// `PyCode_Addr2Location`: the start and end line and column of the instruction at byte
/// offset `addr` (-1 where unknown); always 1.
///
/// # Safety
/// `co` is a valid code object; the output pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_Addr2Location(
    co: *mut PyObject,
    addr: c_int,
    start_line: *mut c_int,
    start_column: *mut c_int,
    end_line: *mut c_int,
    end_column: *mut c_int,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let code = unsafe { code_arg(rt, co) };
    let parts = match code {
        Ok(code) if addr < 0 => {
            let line = first_line(rt, code);
            (line, 0, line, 0)
        }
        Ok(code) => location_at(code, addr).unwrap_or((-1, -1, -1, -1)),
        Err(_) => {
            rt.clear_exception();
            (-1, -1, -1, -1)
        }
    };
    let narrow = |value: i64| c_int::try_from(value).unwrap_or(-1);
    // SAFETY: writable outputs (caller contract).
    unsafe {
        *start_line = narrow(parts.0);
        *start_column = narrow(parts.1);
        *end_line = narrow(parts.2);
        *end_column = narrow(parts.3);
    }
    1
}

/// A code attribute as a new reference.
///
/// # Safety
/// `code` is a valid object.
unsafe fn code_attr(code: *mut PyObject, name: &'static str) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, code) }.and_then(|code| attr(rt, code, name));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyCode_GetCode`: `co_code` (new reference; x2 raises `NotImplementedError`, ADR 0011).
///
/// # Safety
/// `code` is a valid code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_GetCode(code: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { code_attr(code, "co_code") }
}

/// `PyCode_GetVarnames`: `co_varnames` (new reference).
///
/// # Safety
/// `code` is a valid code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_GetVarnames(code: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { code_attr(code, "co_varnames") }
}

/// `PyCode_GetCellvars`: `co_cellvars` (new reference).
///
/// # Safety
/// `code` is a valid code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_GetCellvars(code: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { code_attr(code, "co_cellvars") }
}

/// `PyCode_GetFreevars`: `co_freevars` (new reference).
///
/// # Safety
/// `code` is a valid code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCode_GetFreevars(code: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { code_attr(code, "co_freevars") }
}

/// `PyCode_Optimize`: `code` unchanged (new reference), as in CPython.
///
/// # Safety
/// `code` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn PyCode_Optimize(
    code: *mut PyObject,
    _consts: *mut PyObject,
    _names: *mut PyObject,
    _lnotab: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: a valid object (caller contract).
    unsafe { refcnt::incref(code) };
    code
}

/// `_PyX2_CodeGetNumFree`: `len(co_freevars)` of a code mirror.
///
/// # Safety
/// `op` is a code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_CodeGetNumFree(op: *mut PyObject) -> Py_ssize_t {
    // SAFETY: a code mirror (caller contract).
    let count = unsafe { (*op.cast::<PyCodeObject>()).co_nfreevars };
    Py_ssize_t::try_from(count).unwrap_or(0)
}

/// `_PyX2_CodeGetFirstFree`: the index of the first free variable in the code's
/// `localsplus` names.
///
/// # Safety
/// `op` is a code object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_CodeGetFirstFree(op: *mut PyObject) -> c_int {
    // SAFETY: a code mirror (caller contract).
    unsafe {
        let code = op.cast::<PyCodeObject>();
        (*code).co_nlocalsplus - (*code).co_nfreevars
    }
}

// ---------------------------------------------------------------------------------------
// The Code mirror kind
// ---------------------------------------------------------------------------------------

/// `PyCodeObject` (CPython 3.15.2's public layout on 64-bit hosts).
#[repr(C)]
pub struct PyCodeObject {
    /// `PyObject_VAR_HEAD` (`ob_size` 0: there is no CPython bytecode).
    pub ob_base: PyVarObject,
    /// `co_consts`.
    pub co_consts: *mut PyObject,
    /// `co_names`.
    pub co_names: *mut PyObject,
    /// `co_exceptiontable`.
    pub co_exceptiontable: *mut PyObject,
    /// `co_flags`.
    pub co_flags: c_int,
    /// `co_argcount`.
    pub co_argcount: c_int,
    /// `co_posonlyargcount`.
    pub co_posonlyargcount: c_int,
    /// `co_kwonlyargcount`.
    pub co_kwonlyargcount: c_int,
    /// `co_stacksize`.
    pub co_stacksize: c_int,
    /// `co_firstlineno`.
    pub co_firstlineno: c_int,
    /// Number of local, cell and free variables.
    pub co_nlocalsplus: c_int,
    /// CPython's frame size (x2's slot count).
    pub co_framesize: c_int,
    /// Number of local variables.
    pub co_nlocals: c_int,
    /// Number of cell variables.
    pub co_ncellvars: c_int,
    /// Number of free variables.
    pub co_nfreevars: c_int,
    /// CPython's code version (0).
    pub co_version: u32,
    /// The local, cell and free variable names.
    pub co_localsplusnames: *mut PyObject,
    /// Their `CO_FAST_*` kinds.
    pub co_localspluskinds: *mut PyObject,
    /// `co_filename`.
    pub co_filename: *mut PyObject,
    /// `co_name`.
    pub co_name: *mut PyObject,
    /// `co_qualname`.
    pub co_qualname: *mut PyObject,
    /// `co_linetable`.
    pub co_linetable: *mut PyObject,
    /// CPython's weak reference list (null).
    pub co_weakreflist: *mut PyObject,
    /// CPython's executors (null).
    pub co_executors: *mut c_void,
    /// CPython's cached values (null).
    pub _co_cached: *mut c_void,
    /// CPython's instrumentation version (0).
    pub _co_instrumentation_version: usize,
    /// CPython's monitoring data (null).
    pub _co_monitoring: *mut c_void,
    /// CPython's unique id (0).
    pub _co_unique_id: Py_ssize_t,
    /// CPython's first traceable instruction (0).
    pub _co_firsttraceable: c_int,
    /// CPython's extra data (null).
    pub co_extra: *mut c_void,
    /// The (empty) bytecode area.
    pub co_code_adaptive: [c_char; 8],
}

const _: () = {
    assert!(size_of::<PyCodeObject>() == 216);
    assert!(offset_of!(PyCodeObject, co_consts) == 24);
    assert!(offset_of!(PyCodeObject, co_flags) == 48);
    assert!(offset_of!(PyCodeObject, co_firstlineno) == 68);
    assert!(offset_of!(PyCodeObject, co_nfreevars) == 88);
    assert!(offset_of!(PyCodeObject, co_localsplusnames) == 96);
    assert!(offset_of!(PyCodeObject, co_filename) == 112);
    assert!(offset_of!(PyCodeObject, co_linetable) == 136);
    assert!(offset_of!(PyCodeObject, co_extra) == 200);
    assert!(offset_of!(PyCodeObject, co_code_adaptive) == 208);
};

/// `CO_FAST_ARG_POS`.
const CO_FAST_ARG_POS: u8 = 0x02;
/// `CO_FAST_ARG_KW`.
const CO_FAST_ARG_KW: u8 = 0x04;
/// `CO_FAST_ARG_VAR`.
const CO_FAST_ARG_VAR: u8 = 0x08;
/// `CO_FAST_LOCAL`.
const CO_FAST_LOCAL: u8 = 0x20;
/// `CO_FAST_CELL`.
const CO_FAST_CELL: u8 = 0x40;
/// `CO_FAST_FREE`.
const CO_FAST_FREE: u8 = 0x80;

/// A tuple attribute of a code object.
fn tuple_attr(rt: &mut Rt, code: Value, name: &'static str) -> PyResult<Gc<Tuple>> {
    let value = attr(rt, code, name)?;
    Gc::<Tuple>::downcast(value)
        .ok_or_else(|| rt.raise(Exc::SystemError, "a code attribute is not a tuple"))
}

/// A bytes attribute of a code object, or empty bytes when x2 has none.
fn bytes_attr(rt: &mut Rt, code: Value, name: &'static str) -> PyResult<Value> {
    match attr(rt, code, name) {
        Ok(value) if rt.is_exact(value, BuiltinType::Bytes) => Ok(value),
        Ok(_) => bytes::from_bytes(rt, &[]),
        Err(_) => {
            rt.clear_exception();
            bytes::from_bytes(rt, &[])
        }
    }
}

/// The text of a `str` item (empty for anything else).
fn text_of(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

/// `co_localsplusnames` and `co_localspluskinds` of a code object.
fn localsplus(
    vm: &mut VmThread,
    signature: Signature,
    varnames: Gc<Tuple>,
    cellvars: Gc<Tuple>,
    freevars: Gc<Tuple>,
) -> PyResult<(Value, Value, usize)> {
    let locals: Vec<String> = tuple::as_slice(&varnames)
        .iter()
        .map(|&v| text_of(v))
        .collect();
    let cells: Vec<String> = tuple::as_slice(&cellvars)
        .iter()
        .map(|&v| text_of(v))
        .collect();
    let Signature {
        argcount,
        posonly,
        kwonly,
        flags,
    } = signature;
    let mut kinds = Vec::with_capacity(locals.len() + cells.len() + tuple::len(freevars));
    let star = argcount + kwonly;
    let mut varargs = (flags & 0x4 != 0).then_some(star);
    let varkw = (flags & 0x8 != 0).then(|| star + usize::from(varargs.is_some()));
    for (index, name) in locals.iter().enumerate() {
        let mut kind = CO_FAST_LOCAL;
        if index < argcount {
            kind |= if index < posonly {
                CO_FAST_ARG_POS
            } else {
                CO_FAST_ARG_POS | CO_FAST_ARG_KW
            };
        } else if index < star {
            kind |= CO_FAST_ARG_KW;
        } else if varargs == Some(index) {
            kind |= CO_FAST_ARG_VAR | CO_FAST_ARG_POS;
            varargs = None;
        } else if varkw == Some(index) {
            kind |= CO_FAST_ARG_VAR | CO_FAST_ARG_KW;
        }
        if cells.contains(name) {
            kind |= CO_FAST_CELL;
        }
        kinds.push(kind);
    }
    let cell_only = cells.iter().filter(|name| !locals.contains(name)).count();
    let count = locals.len() + cell_only + tuple::len(freevars);
    let names = rooted(vm, count, |vm, slots| {
        let mut next = 0;
        for &value in tuple::as_slice(&varnames) {
            slots[next] = value;
            next += 1;
        }
        for (&value, name) in tuple::as_slice(&cellvars).iter().zip(&cells) {
            if !locals.contains(name) {
                slots[next] = value;
                kinds.push(CO_FAST_CELL);
                next += 1;
            }
        }
        for &value in tuple::as_slice(&freevars) {
            slots[next] = value;
            kinds.push(CO_FAST_FREE);
            next += 1;
        }
        tuple::from_slice(&mut vm.rt, slots)
    })?;
    let kinds = bytes::from_bytes(&mut vm.rt, &kinds)?;
    Ok((names, kinds, count))
}

/// The argument counts and `co_flags` a code object reports (a stand-in reports the fields it
/// was made with).
#[derive(Clone, Copy)]
struct Signature {
    argcount: usize,
    posonly: usize,
    kwonly: usize,
    flags: u32,
}

/// An int attribute of a code object (0 when it is not a small int).
fn int_attr(rt: &mut Rt, code: Value, name: &'static str) -> PyResult<i64> {
    Ok(int::to_i64(attr(rt, code, name)?).unwrap_or(0))
}

/// Fills a fresh code mirror (`KindOps` `init`).
///
/// # Safety
/// `op` is a fresh code mirror of `value` (`KindOps` contract).
unsafe fn code_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(code) = Gc::<Code>::downcast(value) else {
        return Err(rt.raise(Exc::SystemError, "a code mirror of a non-code value"));
    };
    let consts = attr(rt, value, "co_consts")?;
    let names = attr(rt, value, "co_names")?;
    let varnames = tuple_attr(rt, value, "co_varnames")?;
    let cellvars = tuple_attr(rt, value, "co_cellvars")?;
    let freevars = tuple_attr(rt, value, "co_freevars")?;
    let stacksize = int_attr(rt, value, "co_stacksize")?;
    let first_line = int_attr(rt, value, "co_firstlineno")?;
    let count = |value: i64| usize::try_from(value).unwrap_or(0);
    let signature = Signature {
        argcount: count(int_attr(rt, value, "co_argcount")?),
        posonly: count(int_attr(rt, value, "co_posonlyargcount")?),
        kwonly: count(int_attr(rt, value, "co_kwonlyargcount")?),
        flags: u32::try_from(int_attr(rt, value, "co_flags")?).unwrap_or(0),
    };
    let exceptiontable = bytes_attr(rt, value, "co_exceptiontable")?;
    let linetable = bytes_attr(rt, value, "co_linetable")?;
    // SAFETY: the C API runtime is a `VmThread`'s.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (plus_names, plus_kinds, nlocalsplus) =
        localsplus(vm, signature, varnames, cellvars, freevars)?;
    let rt = &mut vm.rt;
    let narrow = |count: usize| c_int::try_from(count).unwrap_or(c_int::MAX);
    let fields = op.cast::<PyCodeObject>();
    // SAFETY: `op` is a fresh mirror of `PyCodeObject` size (zeroed past the header).
    unsafe {
        (*fields).co_flags = c_int::try_from(signature.flags).unwrap_or(0);
        (*fields).co_argcount = narrow(signature.argcount);
        (*fields).co_posonlyargcount = narrow(signature.posonly);
        (*fields).co_kwonlyargcount = narrow(signature.kwonly);
        (*fields).co_stacksize = c_int::try_from(stacksize).unwrap_or(1);
        (*fields).co_firstlineno = c_int::try_from(first_line).unwrap_or(c_int::MAX);
        (*fields).co_nlocalsplus = narrow(nlocalsplus);
        (*fields).co_framesize = narrow(code.framesize());
        (*fields).co_nlocals = narrow(tuple::len(varnames));
        (*fields).co_ncellvars = narrow(tuple::len(cellvars));
        (*fields).co_nfreevars = narrow(tuple::len(freevars));
    }
    // SAFETY: field addresses of the fresh mirror.
    let owned = unsafe {
        [
            (&raw mut (*fields).co_consts, consts),
            (&raw mut (*fields).co_names, names),
            (&raw mut (*fields).co_exceptiontable, exceptiontable),
            (&raw mut (*fields).co_localsplusnames, plus_names),
            (&raw mut (*fields).co_localspluskinds, plus_kinds),
            (&raw mut (*fields).co_filename, code.filename()),
            (&raw mut (*fields).co_name, code.name()),
            (&raw mut (*fields).co_qualname, code.qualname()),
            (&raw mut (*fields).co_linetable, linetable),
        ]
    };
    for (field, item) in owned {
        // SAFETY: after init; `item` is live (held by the code object or this frame).
        let object = unsafe { mirror::try_new_ref(rt, item) }?;
        // SAFETY: `field` points into the fresh mirror.
        unsafe { field.write(object) };
    }
    Ok(())
}

/// Visits the references a code mirror owns, for the C API's cycle detection
/// (`cycles::owned`).
///
/// # Safety
/// `op` is a Code mirror.
pub unsafe fn visit_owned(op: *mut PyObject, f: &mut dyn FnMut(*mut PyObject)) {
    let fields = op.cast::<PyCodeObject>();
    // SAFETY: the fields hold null or owned references.
    unsafe {
        for field in [
            (*fields).co_consts,
            (*fields).co_names,
            (*fields).co_exceptiontable,
            (*fields).co_localsplusnames,
            (*fields).co_localspluskinds,
            (*fields).co_filename,
            (*fields).co_name,
            (*fields).co_qualname,
            (*fields).co_linetable,
        ] {
            if !field.is_null() {
                f(field);
            }
        }
    }
}

/// Releases the references a code mirror owns (`KindOps` `clear`).
///
/// # Safety
/// `op` is a code mirror being released (`KindOps` contract).
unsafe fn code_clear(_rt: &mut Rt, op: *mut PyObject) {
    let fields = op.cast::<PyCodeObject>();
    // SAFETY: the fields hold null or owned references.
    unsafe {
        for field in [
            &raw mut (*fields).co_consts,
            &raw mut (*fields).co_names,
            &raw mut (*fields).co_exceptiontable,
            &raw mut (*fields).co_localsplusnames,
            &raw mut (*fields).co_localspluskinds,
            &raw mut (*fields).co_filename,
            &raw mut (*fields).co_name,
            &raw mut (*fields).co_qualname,
            &raw mut (*fields).co_linetable,
        ] {
            refcnt::xdecref(ptr::replace(field, null_mut()));
        }
    }
}

/// The operations of [`MirrorKind::Code`].
static CODE_OPS: KindOps = KindOps {
    size: |_, _| size_of::<PyCodeObject>(),
    init: code_init,
    bind: None,
    refresh: None,
    clear: Some(code_clear),
    live_size: None,
    set_live_size: None,
};

/// Registers the `Code` kind (called from `runtime::init`).
pub fn init() {
    // SAFETY: called once from `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Code, &CODE_OPS) };
}

// ---------------------------------------------------------------------------------------
// Frame objects
// ---------------------------------------------------------------------------------------

/// `PyFrame_New`: a frame object for `code` with `globals` and `locals` (a new dict when
/// null) that is not running (new reference).
///
/// # Safety
/// `code` is a code object; `globals` a dict; `locals` null or a mapping.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_New(
    _tstate: *mut c_void,
    code: *mut PyObject,
    globals: *mut PyObject,
    locals: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid objects (caller contract).
        let code = unsafe { code_arg(&mut vm.rt, code) }?;
        // SAFETY: as above.
        let globals = unsafe { mirror::value(&mut vm.rt, globals) }?;
        let locals = if locals.is_null() {
            dict::new(&mut vm.rt)?
        } else {
            // SAFETY: as above.
            unsafe { mirror::value(&mut vm.rt, locals) }?
        };
        let builtins = builtins_from_globals(vm, globals)?;
        let function = vm::function::new(vm, code, globals, builtins)?;
        vm::traceback::detached_frame(vm, function, locals)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// A frame attribute as a new reference (null without an exception for `None` when
/// `none_is_null`).
///
/// # Safety
/// `frame` is a valid object.
unsafe fn frame_attr(
    frame: *mut PyObject,
    name: &'static str,
    none_is_null: bool,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, frame) }.and_then(|frame| attr(rt, frame, name));
    if none_is_null && matches!(result, Ok(value) if value.is_none()) {
        return null_mut();
    }
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyFrame_GetCode`: the frame's code (new reference).
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetCode(frame: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { frame_attr(frame, "f_code", false) }
}

/// `PyFrame_GetBack`: the calling frame (new reference), or null without an exception.
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetBack(frame: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { frame_attr(frame, "f_back", true) }
}

/// `PyFrame_GetLocals`: `frame.f_locals` (new reference).
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetLocals(frame: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { frame_attr(frame, "f_locals", false) }
}

/// `PyFrame_GetGlobals`: `frame.f_globals` (new reference).
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetGlobals(frame: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { frame_attr(frame, "f_globals", false) }
}

/// `PyFrame_GetBuiltins`: `frame.f_builtins` (new reference).
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetBuiltins(frame: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { frame_attr(frame, "f_builtins", false) }
}

/// `PyFrame_GetGenerator`: the generator, coroutine or async generator of the frame (new
/// reference), or null without an exception.
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetGenerator(frame: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { frame_attr(frame, "f_generator", true) }
}

/// An int frame attribute (-1 when it is not an int or cannot be read).
///
/// # Safety
/// `frame` is a valid object.
unsafe fn frame_int(frame: *mut PyObject, name: &'static str) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, frame) }.and_then(|frame| attr(rt, frame, name));
    if let Ok(value) = result {
        int::to_i64(value)
            .and_then(|n| c_int::try_from(n).ok())
            .unwrap_or(-1)
    } else {
        rt.clear_exception();
        -1
    }
}

/// `PyFrame_GetLineNumber`: the line the frame is executing.
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetLineNumber(frame: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { frame_int(frame, "f_lineno") }
}

/// `PyFrame_GetLasti`: `frame.f_lasti` (-1 before the first instruction).
///
/// # Safety
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetLasti(frame: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { frame_int(frame, "f_lasti") }.max(-1)
}

/// `PyFrame_GetVar`: the value of the local, cell or free variable `name` of a function
/// frame (new reference); `NameError` when it does not exist or is unbound.
///
/// # Safety
/// `frame` is a valid frame object; `name` a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetVar(
    frame: *mut PyObject,
    name: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (caller contract).
        let frame = unsafe { mirror::value(rt, frame) }?;
        // SAFETY: as above.
        let name = unsafe { mirror::value(rt, name) }?;
        if !rt.has_type_flags(name, objects::TypeFlags::STR_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                format!("name must be str, not {}", rt.type_name(name)),
            ));
        }
        let code = attr(rt, frame, "f_code")?;
        if Gc::<Code>::downcast(code).is_some_and(|code| code.flags() & CO_OPTIMIZED != 0) {
            let locals = attr(rt, frame, "f_locals")?;
            match container::getitem(rt, locals, name) {
                Ok(value) => return Ok(value),
                Err(_) if rt.pending_matches(Exc::KeyError) => rt.clear_exception(),
                Err(error) => return Err(error),
            }
        }
        let text = objects::repr::repr(rt, name)?;
        let text = text_of(text);
        Err(rt.raise(Exc::NameError, format!("variable {text} does not exist")))
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyFrame_GetVarString`: `PyFrame_GetVar` with a C-string name.
///
/// # Safety
/// `frame` is a valid frame object; `name` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrame_GetVarString(
    frame: *mut PyObject,
    name: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: caller contract.
    let Ok(name) = (unsafe { c_str(rt, name) }) else {
        return null_mut();
    };
    // SAFETY: the name is held in this frame while the borrowed reference is used.
    unsafe {
        let op = mirror::new_ref(rt, name);
        if op.is_null() {
            return null_mut();
        }
        let result = PyFrame_GetVar(frame, op);
        refcnt::decref(op);
        result
    }
}

/// `PyFrame_FastToLocalsWithError`: 0 (frame locals are always current, PEP 667).
#[unsafe(no_mangle)]
pub const extern "C" fn PyFrame_FastToLocalsWithError(_frame: *mut PyObject) -> c_int {
    0
}

/// `PyFrame_FastToLocals`: nothing (frame locals are always current, PEP 667).
#[unsafe(no_mangle)]
pub const extern "C" fn PyFrame_FastToLocals(_frame: *mut PyObject) {}

/// `PyFrame_LocalsToFast`: nothing (frame locals write through, PEP 667).
#[unsafe(no_mangle)]
pub const extern "C" fn PyFrame_LocalsToFast(_frame: *mut PyObject, _clear: c_int) {}
