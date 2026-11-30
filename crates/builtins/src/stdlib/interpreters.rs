//! The native `_interpreters` module (PEP 734's primitives; docs/design/subinterpreters.md,
//! ADR 0089).
//!
//! The Rust part owns what crosses interpreters: creating, destroying, listing and entering
//! interpreters through [`vm::interpreters`], and moving *wire values* between heaps. A wire
//! value is `None`, a `bool`, `int`, `float`, `str`, `bytes` or a tuple of wire values; it is
//! copied into interpreter-neutral Rust data ([`XiData`]) in the source interpreter and rebuilt
//! in the target. The Python part (`GLUE`, run once per interpreter when the module is created)
//! holds the API layer: argument checks with CPython's messages, the exception classes,
//! configuration namespaces, the encoding of shareable objects into wire values (registered
//! types, stateless functions as marshalled code, pickle fallback with CPython's
//! `<fake __main__>` retry) and the target-side request handler. `_interpqueues` reuses both.

use core::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use abi::{Ins, Op, Value};
use num_bigint::BigInt;
use objects::TypeFlags;
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferProcs};
use objects::bytes::{self, Bytes};
use objects::dict::{self, Dict};
use objects::list;
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, call, descr, int, intern};
use vm::interpreters::{self as registry, Config, EnterError, GilMode, WHENCE_STDLIB};
use vm::program::{self, Invocation};
use vm::{StateKey, TypeKey, VmThread};

/// The interpreter's target-side request handler (`_target` in `GLUE`).
static HANDLER: StateKey = StateKey::new("_interpreters.handler");

/// The interpreter's `GLUE` namespace, which `_interpqueues` builds on.
static GLUE_NAMESPACE: StateKey = StateKey::new("_interpreters.glue");

/// A wire value copied out of one heap, rebuilt in another (CPython's `_PyXIData_t` for the
/// types that cross by value).
#[derive(Debug, Clone, PartialEq)]
pub enum XiData {
    /// `None`.
    None,
    /// A `bool`.
    Bool(bool),
    /// An `int`.
    Int(BigInt),
    /// A `float`.
    Float(f64),
    /// A `str` of Unicode scalar values.
    Text(String),
    /// A `str` holding lone surrogates, as code points.
    Points(Vec<u32>),
    /// A `bytes`.
    Bytes(Vec<u8>),
    /// A `tuple`.
    Tuple(Vec<Self>),
}

impl XiData {
    /// Copies the wire value `value` out of `rt`'s heap; `None` when `value` (or an item of a
    /// tuple) is not a wire value: exact `None`, `bool`, `int`, `float`, `str`, `bytes`, `tuple`.
    pub fn from_value(rt: &mut Rt, value: Value) -> PyResult<Option<Self>> {
        rt.check_native_stack(" while sharing an object")?;
        if value.is_none() {
            return Ok(Some(Self::None));
        }
        if value.is_bool() {
            return Ok(Some(Self::Bool(value == Value::TRUE)));
        }
        if value.is_float() {
            return Ok(Some(Self::Float(value.as_f64())));
        }
        if value.is_int() || rt.is_exact(value, BuiltinType::Int) {
            return Ok(Some(Self::Int(int::to_big(value))));
        }
        if let Some(text) = Gc::<Str>::exact(value) {
            let points: Vec<u32> = string::code_points(text).collect();
            let scalars: Option<String> =
                points.iter().map(|&point| char::from_u32(point)).collect();
            return Ok(Some(scalars.map_or(Self::Points(points), Self::Text)));
        }
        if rt.is_exact(value, BuiltinType::Bytes) {
            let data = Gc::<Bytes>::downcast(value).expect("exact bytes");
            return Ok(Some(Self::Bytes(bytes::as_bytes(&data).to_vec())));
        }
        if let Some(items) = Gc::<Tuple>::exact(value) {
            let mut copied = Vec::with_capacity(tuple::len(items));
            for index in 0..tuple::len(items) {
                let Some(item) = Self::from_value(rt, tuple::item(items, index))? else {
                    return Ok(None);
                };
                copied.push(item);
            }
            return Ok(Some(Self::Tuple(copied)));
        }
        Ok(None)
    }

    /// Builds the value in `rt`'s heap.
    pub fn to_value(&self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::None => Ok(Value::NONE),
            Self::Bool(flag) => Ok(if *flag { Value::TRUE } else { Value::FALSE }),
            Self::Int(number) => int::from_big(rt, number.clone()),
            Self::Float(number) => Ok(Value::from_f64(*number)),
            Self::Text(text) => string::from_str(rt, text),
            Self::Points(points) => string::from_code_points(rt, points),
            Self::Bytes(data) => bytes::from_bytes(rt, data),
            Self::Tuple(items) => {
                let built = tuple::new_uninitialized(rt, items.len())?;
                for (index, item) in items.iter().enumerate() {
                    let value = item.to_value(rt)?;
                    // SAFETY: the tuple is private to this loop until it is returned.
                    unsafe { tuple::set_initial_item(rt, built, index, value) };
                }
                Ok(built.value(rt))
            }
        }
    }
}

/// An interpreter id the Python layer validated.
fn id_arg(rt: &mut Rt, value: Value) -> PyResult<i64> {
    int::to_i64(value).ok_or_else(|| rt.raise(Exc::OverflowError, "int too big to convert"))
}

/// A small int as a value.
const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

/// The configuration in a 7-tuple `(use_main_obmalloc, allow_fork, allow_exec, allow_threads,
/// allow_daemon_threads, check_multi_interp_extensions, gil)`.
fn config_from_tuple(rt: &mut Rt, value: Value) -> PyResult<Config> {
    let fields = Gc::<Tuple>::exact(value)
        .filter(|fields| tuple::len(*fields) == 7)
        .ok_or_else(|| rt.raise(Exc::TypeError, "bad config"))?;
    let flag = |index| tuple::item(fields, index) == Value::TRUE;
    let gil = Gc::<Str>::exact(tuple::item(fields, 6))
        .and_then(|name| GilMode::from_name(&name.to_string()))
        .ok_or_else(|| rt.raise(Exc::ValueError, "unsupported interpreter config .gil value"))?;
    Ok(Config {
        use_main_obmalloc: flag(0),
        allow_fork: flag(1),
        allow_exec: flag(2),
        allow_threads: flag(3),
        allow_daemon_threads: flag(4),
        check_multi_interp_extensions: flag(5),
        gil,
    })
}

/// The 7-tuple form of `config` (see [`config_from_tuple`]).
fn config_tuple(rt: &mut Rt, config: Config) -> PyResult<Value> {
    let gil = intern::intern_static(rt, config.gil.name())?;
    let flag = |on: bool| if on { Value::TRUE } else { Value::FALSE };
    tuple::from_slice(
        rt,
        &[
            flag(config.use_main_obmalloc),
            flag(config.allow_fork),
            flag(config.allow_exec),
            flag(config.allow_threads),
            flag(config.allow_daemon_threads),
            flag(config.check_multi_interp_extensions),
            gil,
        ],
    )
}

/// Starts a new interpreter the way the CLI starts the main one: the start-up record,
/// builtins, the embedder's hook (the JIT), then CPython's subinterpreter start-up.
fn start_child(child: &mut VmThread, startup: Option<&Invocation>) -> Result<(), String> {
    let started = (|| -> PyResult<()> {
        let options = match startup {
            Some(invocation) => {
                program::configure(child, invocation)?;
                crate::InstallOptions {
                    argv: invocation.argv.clone(),
                    path: Some(invocation.path.clone()),
                    bytes_warning: invocation.bytes_warning,
                    warnoptions: invocation.warnoptions.clone(),
                    leaves_off: invocation.leaves_off,
                }
            }
            None => crate::InstallOptions::default(),
        };
        crate::install_with_options(child, &options)?;
        registry::run_new_interpreter_hook(child);
        if child.native_initializer("_jit").is_some() {
            crate::sys::refresh_builtin_module_names(child)?;
        }
        program::start_subinterpreter(child)
    })();
    started.map_err(|_| {
        let exception = child.rt.take_exception();
        vm::traceback::format_exception(child, exception)
    })
}

/// `_x_create(config, reqrefs)`: the new interpreter's id; `RuntimeError` with the start-up
/// failure's text.
fn x_create(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let config = config_from_tuple(rt, args[0])?;
    let requires_ref = args[1] == Value::TRUE;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    match registry::create(vm, config, WHENCE_STDLIB, requires_ref, start_child) {
        Ok(id) => Ok(small(id)),
        Err(message) => Err(vm.rt.raise(Exc::RuntimeError, message)),
    }
}

/// The status code of an [`EnterError`] for the Python layer (1 not found, 2 running,
/// 3 current); a thread-state failure raises `RuntimeError`.
fn status(rt: &mut Rt, error: EnterError) -> PyResult<Value> {
    match error {
        EnterError::NotFound => Ok(small(1)),
        EnterError::Running => Ok(small(2)),
        EnterError::Current => Ok(small(3)),
        EnterError::Thread(message) => Err(rt.raise(Exc::RuntimeError, message)),
    }
}

/// `_x_destroy(id)`: 0, or the [`status`] code.
fn x_destroy(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    match registry::destroy(vm, id) {
        Ok(()) => Ok(small(0)),
        Err(error) => status(&mut vm.rt, error),
    }
}

/// `_x_list()`: `[(id, whence), ...]`, the main interpreter first.
fn x_list(rt: &mut Rt, _module: Value, _args: &[Value]) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let all = registry::list(unsafe { VmThread::from_rt(rt) });
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("a fresh list");
    for (id, whence) in all {
        let pair = tuple::from_slice(rt, &[small(id), small(whence)])?;
        list::append(rt, items, pair)?;
    }
    Ok(result)
}

/// `_x_current()`: `(id, whence)` of the running interpreter.
fn x_current(rt: &mut Rt, _module: Value, _args: &[Value]) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let id = registry::id_of(vm);
    let whence = registry::lookup(vm, id).map_or(registry::WHENCE_UNKNOWN, |info| info.whence);
    tuple::from_slice(&mut vm.rt, &[small(id), small(whence)])
}

/// `_x_lookup(id)`: `None`, or `(whence, config, running)`.
fn x_lookup(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let Some(info) = registry::lookup(unsafe { VmThread::from_rt(rt) }, id) else {
        return Ok(Value::NONE);
    };
    let config = config_tuple(rt, info.config)?;
    let running = if info.running {
        Value::TRUE
    } else {
        Value::FALSE
    };
    tuple::from_slice(rt, &[small(info.whence), config, running])
}

/// `_x_incref(id, implieslink)`: whether the id is known.
fn x_incref(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let found = registry::incref(unsafe { VmThread::from_rt(rt) }, id, args[1] == Value::TRUE);
    Ok(if found { Value::TRUE } else { Value::FALSE })
}

/// `_x_decref(id)`: 0, or the [`status`] code of a destruction it triggered.
fn x_decref(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    match registry::decref(vm, id) {
        Ok(true) => Ok(small(0)),
        Ok(false) => Ok(small(1)),
        Err(error) => status(&mut vm.rt, error),
    }
}

/// `_x_set_handler((target, call_prepare, call_finish, call_failed))`: records this
/// interpreter's target-side request handlers.
fn x_set_handler(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&HANDLER, args[0]);
    Ok(Value::NONE)
}

/// The request handlers of `vm` (a 4-tuple, see [`x_set_handler`]), importing `_interpreters`
/// there first if needed.
fn handlers(vm: &mut VmThread) -> PyResult<Gc<Tuple>> {
    if vm.state(&HANDLER).is_unbound() {
        let name = intern::intern_static(&mut vm.rt, "_interpreters")?;
        let level = small(0);
        vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    }
    Gc::<Tuple>::exact(vm.state(&HANDLER))
        .filter(|found| tuple::len(*found) == 4)
        .ok_or_else(|| {
            vm.rt
                .raise(Exc::RuntimeError, "_interpreters has no request handlers")
        })
}

/// Whether the wire request is a call (`('call', func, args, kwargs)`).
fn is_call(request: &XiData) -> bool {
    matches!(request, XiData::Tuple(items)
        if matches!(items.first(), Some(XiData::Text(op)) if op == "call"))
}

/// Serves a call request: the Python layer rebuilds the callable and its arguments, then the
/// call is made from Rust with no Python frame (CPython's `_make_call`), and the Python layer
/// encodes the result or snapshots the exception.
fn serve_call(target: &mut VmThread, handlers: Gc<Tuple>, request: Value) -> PyResult<Value> {
    let prepare = tuple::item(handlers, 1);
    let prepared = call::call(&mut target.rt, prepare, &[request], Value::NONE)?;
    let prepared = Gc::<Tuple>::exact(prepared)
        .ok_or_else(|| target.rt.raise(Exc::RuntimeError, "bad prepared call"))?;
    let head = tuple::item(prepared, 0);
    if !head.is_none() {
        return Ok(head);
    }
    let function = tuple::item(prepared, 1);
    let positional = Gc::<Tuple>::exact(tuple::item(prepared, 2)).expect("positional tuple");
    let names = Gc::<Tuple>::exact(tuple::item(prepared, 3)).expect("keyword names");
    let values = Gc::<Tuple>::exact(tuple::item(prepared, 4)).expect("keyword values");
    // The tuples, held in locals, keep every argument alive across the call.
    let mut arguments = tuple::as_slice(&positional).to_vec();
    arguments.extend_from_slice(tuple::as_slice(&values));
    let kwnames = if tuple::len(names) == 0 {
        Value::NONE
    } else {
        names.value(&target.rt)
    };
    let called = call::call(&mut target.rt, function, &arguments, kwnames);
    let (finisher, argument) = match called {
        Ok(result) => (tuple::item(handlers, 2), result),
        Err(_) => (tuple::item(handlers, 3), target.rt.take_exception()),
    };
    call::call(&mut target.rt, finisher, &[argument], Value::NONE)
}

/// Runs the request in the target interpreter: rebuilds it, calls the handler, copies the
/// reply out. An error is the text of the exception the handler machinery raised.
fn serve(target: &mut VmThread, request: &XiData) -> Result<XiData, String> {
    let served = (|| -> PyResult<Option<XiData>> {
        if let Some(script) = plain_script(request)
            && let Some(namespace) = main_namespace(target)?
        {
            let reply = serve_plain_exec(target, script, namespace)?;
            return XiData::from_value(&mut target.rt, reply);
        }
        let handlers = handlers(target)?;
        let calling = is_call(request);
        let request = request.to_value(&mut target.rt)?;
        let reply = if calling {
            serve_call(target, handlers, request)?
        } else {
            let handler = tuple::item(handlers, 0);
            call::call(&mut target.rt, handler, &[request], Value::NONE)?
        };
        XiData::from_value(&mut target.rt, reply)
    })();
    match served {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err("the request handler returned a value that cannot cross".to_owned()),
        Err(_) => {
            let exception = target.rt.take_exception();
            Err(vm::traceback::format_exception(target, exception))
        }
    }
}

/// The marshalled script of an `exec` request that shares no names (`('exec', (), code)`).
fn plain_script(request: &XiData) -> Option<&[u8]> {
    match request {
        XiData::Tuple(items) => match items.as_slice() {
            [
                XiData::Text(op),
                XiData::Tuple(shared),
                XiData::Bytes(script),
            ] if op == "exec" && shared.is_empty() => Some(script),
            _ => None,
        },
        _ => None,
    }
}

/// `sys.modules['__main__'].__dict__` of `vm`, when there is one.
fn main_namespace(vm: &mut VmThread) -> PyResult<Option<Gc<Dict>>> {
    let Some(modules) = Gc::<Dict>::exact(vm.modules()) else {
        return Ok(None);
    };
    let key = intern::intern_static(&mut vm.rt, "__main__")?;
    let Some(main) = dict::lookup(&mut vm.rt, modules, key)? else {
        return Ok(None);
    };
    Ok(Gc::<vm::module::Module>::downcast(main).map(vm::module::namespace))
}

/// Runs a plain `exec` request without the Python layer, which is imported only to snapshot an
/// exception: a subinterpreter that only runs scripts never pays for it.
fn serve_plain_exec(target: &mut VmThread, script: &[u8], namespace: Gc<Dict>) -> PyResult<Value> {
    let ran = (|| -> PyResult<()> {
        let name = intern::intern_static(&mut target.rt, "marshal")?;
        let marshal = vm::import::import_name(
            target,
            name,
            Value::NONE,
            Value::NONE,
            Value::NONE,
            small(0),
        )?;
        let key = intern::intern_static(&mut target.rt, "loads")?;
        let loads = objects::attribute::getattr(&mut target.rt, marshal, key)?;
        let data = bytes::from_bytes(&mut target.rt, script)?;
        let code = call::call(&mut target.rt, loads, &[data], Value::NONE)?;
        let builtins = Gc::<Dict>::downcast(target.builtins()).expect("the builtins namespace");
        let key = intern::intern_static(&mut target.rt, "exec")?;
        let exec = dict::lookup(&mut target.rt, builtins, key)?.ok_or_else(|| {
            target
                .rt
                .raise(Exc::RuntimeError, "builtins.exec is missing")
        })?;
        let globals = namespace.value(&target.rt);
        call::call(&mut target.rt, exec, &[code, globals, globals], Value::NONE).map(drop)
    })();
    if ran.is_ok() {
        let ok = intern::intern_static(&mut target.rt, "ok")?;
        return tuple::from_slice(&mut target.rt, &[ok, Value::NONE]);
    }
    let exception = target.rt.take_exception();
    let failed = tuple::item(handlers(target)?, 3);
    call::call(&mut target.rt, failed, &[exception], Value::NONE)
}

/// `_x_run(id, request)`: the target's reply, or the [`status`] code 1 or 2.
fn x_run(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    let Some(request) = XiData::from_value(rt, args[1])? else {
        return Err(rt.raise(Exc::TypeError, "request is not a wire value"));
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    unpin_released(vm)?;
    match registry::enter(vm, id, move |target| serve(target, &request)) {
        Ok(Ok(reply)) => reply.to_value(&mut vm.rt),
        Ok(Err(message)) => Err(vm.rt.raise(Exc::RuntimeError, message)),
        Err(error) => status(&mut vm.rt, error),
    }
}

/// `_x_returns_value(code)`: whether the code returns something other than `None` somewhere
/// (CPython's `_PyCode_ReturnsOnlyNone`, negated): x2 compiles `return None` and the implicit
/// return to `RETURN_NONE`, so any `RETURN` returns a value.
fn x_returns_value(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let Some(code) = Gc::<vm::code::Code>::downcast(args[0]) else {
        return Err(rt.raise(Exc::TypeError, "expected a code object"));
    };
    Ok(if returns_value(code.canon()) {
        Value::TRUE
    } else {
        Value::FALSE
    })
}

/// Whether canonical words `words` contain a `RETURN` instruction.
fn returns_value(words: &[Ins]) -> bool {
    let mut offset = 0;
    while let Some(first) = words.get(offset) {
        let prefix = first.prefix_words();
        let Some(word) = words.get(offset + prefix) else { break };
        offset += 1 + prefix;
        let Some(op) = word.op() else { continue };
        if op.canonical() == Op::RETURN {
            return true;
        }
        offset += usize::from(op.info().x.is_some());
    }
    false
}

/// `_x_global_names(code)`: the names the code loads as globals, deduplicated.
fn x_global_names(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let Some(code) = Gc::<vm::code::Code>::downcast(args[0]) else {
        return Err(rt.raise(Exc::TypeError, "expected a code object"));
    };
    let result = list::from_slice(rt, &[])?;
    let names = Gc::<list::List>::downcast(result).expect("a fresh list");
    for site in 0..code.global_site_count() {
        let name = code.global_name(site);
        if !list::contains(rt, names, name)? {
            list::append(rt, names, name)?;
        }
    }
    Ok(result)
}

/// The memoryviews an interpreter shares, by token: they keep the shared memory exported and
/// alive until every view of it in other interpreters is gone.
static PINS: StateKey = StateKey::new("_interpreters.pins");

/// Registry identity of `_interpreters.CrossInterpreterBufferView`.
static BUFFER_VIEW_TYPE: TypeKey = TypeKey::new("_interpreters.CrossInterpreterBufferView");

/// The next pin token (unique in the process).
static NEXT_PIN: AtomicI64 = AtomicI64::new(1);

/// One shared memoryview: its owner interpreter, its token in the owner's [`PINS`], and the
/// flag its view sets when the collector frees it.
struct Pin {
    owner: i64,
    token: i64,
    released: Arc<AtomicBool>,
}

/// Every shared memoryview of the process.
static SHARED: Mutex<Vec<Pin>> = Mutex::new(Vec::new());

/// The payload of a `CrossInterpreterBufferView`: another interpreter's memory, described as
/// its memoryview exported it (CPython's `xibufferview`).
struct SharedBuffer {
    data: *mut u8,
    len: usize,
    readonly: bool,
    itemsize: usize,
    format: String,
    shape: Vec<usize>,
    strides: Vec<isize>,
    /// Set when this view dies, so the owner unpins its memoryview.
    released: Arc<AtomicBool>,
}

impl Drop for SharedBuffer {
    fn drop(&mut self) {
        self.released.store(true, Ordering::Release);
    }
}

// SAFETY: the payload holds no GC values; dropping it only sets an atomic flag and frees
// Rust-owned vectors.
unsafe impl NativeObject for SharedBuffer {}

/// `BufferProcs` of `CrossInterpreterBufferView`.
static SHARED_PROCS: BufferProcs = BufferProcs::new(shared_export);

/// Exports the shared memory as its owner's memoryview described it.
unsafe fn shared_export(rt: &mut Rt, value: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let Some(shared) = native::get::<SharedBuffer>(&value) else {
        return Err(rt.raise(Exc::SystemError, "not a cross-interpreter buffer view"));
    };
    let access = if shared.readonly {
        BufferAccess::ReadOnly
    } else {
        BufferAccess::Writable
    };
    // SAFETY: the owner interpreter keeps the exporting memoryview (and so the memory) alive
    // until this view's payload is dropped, and the description is the memoryview's own.
    Ok(unsafe {
        BufferExport::new(
            shared.data,
            shared.len,
            &shared.format,
            shared.itemsize,
            shared.shape.clone(),
            shared.strides.clone(),
            access,
            None,
        )
    })
}

/// Drops the pins of `vm`'s memoryviews whose views in other interpreters are gone.
fn unpin_released(vm: &mut VmThread) -> PyResult<()> {
    let owner = registry::id_of(vm);
    let released: Vec<i64> = {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        let mut released = Vec::new();
        shared.retain(|pin| {
            let gone = pin.owner == owner && pin.released.load(Ordering::Acquire);
            if gone {
                released.push(pin.token);
            }
            !gone
        });
        released
    };
    let Some(pins) = Gc::<Dict>::downcast(vm.state(&PINS)) else {
        return Ok(());
    };
    for token in released {
        let key = small(token);
        if dict::delitem(&mut vm.rt, pins, key).is_err() && !vm.rt.catch(Exc::KeyError) {
            return Err(vm.rt.raised());
        }
    }
    Ok(())
}

/// Whether another interpreter still views memory interpreter `owner` shared: such an
/// interpreter is finalized but never freed (`vm::interpreters::set_viewed_check`), so the
/// views stay valid, as CPython leaks objects other interpreters reference.
fn shared_viewed(owner: i64) -> bool {
    SHARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|pin| pin.owner == owner && !pin.released.load(Ordering::Acquire))
}

/// Forgets the pins of an interpreter that ends with no view of its memory left elsewhere.
fn forget_pins(vm: &mut VmThread) {
    let owner = registry::id_of(vm);
    SHARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|pin| pin.owner != owner);
}

/// `_x_pin(view)`: shares memoryview `view`: keeps it alive in this interpreter and returns
/// the wire description `(owner, token, address, nbytes, readonly, itemsize, format, shape,
/// strides)` other interpreters build a `CrossInterpreterBufferView` from.
fn x_pin(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let view = args[0];
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    unpin_released(vm)?;
    let Some(parts) = buffer::raw_parts(&view) else {
        return Err(vm.rt.raise(
            Exc::ValueError,
            "operation forbidden on released memoryview object",
        ));
    };
    let address = parts.buf.addr();
    let (len, readonly, itemsize) = (parts.len, parts.readonly, parts.itemsize);
    let format = parts.format.to_owned();
    let shape: Vec<i64> = parts
        .shape
        .iter()
        .map(|&n| i64::try_from(n).unwrap_or(i64::MAX))
        .collect();
    let strides: Vec<i64> = parts
        .strides
        .iter()
        .map(|&n| i64::try_from(n).unwrap_or(i64::MAX))
        .collect();
    let token = NEXT_PIN.fetch_add(1, Ordering::Relaxed);
    let pins = if let Some(pins) = Gc::<Dict>::downcast(vm.state(&PINS)) {
        pins
    } else {
        let fresh = dict::new(&mut vm.rt)?;
        vm.set_state(&PINS, fresh);
        vm.at_teardown(forget_pins);
        Gc::<Dict>::downcast(fresh).expect("a fresh dict")
    };
    dict::setitem(&mut vm.rt, pins, small(token), view)?;
    let owner = registry::id_of(vm);
    let rt = &mut vm.rt;
    let address = int::from_i64(rt, i64::try_from(address).expect("user-space address"))?;
    let len_value = int::from_i64(rt, i64::try_from(len).unwrap_or(i64::MAX))?;
    let itemsize = int::from_i64(rt, i64::try_from(itemsize).unwrap_or(i64::MAX))?;
    let format = string::from_str(rt, &format)?;
    let shape = int_tuple(rt, &shape)?;
    let strides = int_tuple(rt, &strides)?;
    tuple::from_slice(
        rt,
        &[
            small(owner),
            small(token),
            address,
            len_value,
            if readonly { Value::TRUE } else { Value::FALSE },
            itemsize,
            format,
            shape,
            strides,
        ],
    )
}

/// A tuple of ints.
fn int_tuple(rt: &mut Rt, numbers: &[i64]) -> PyResult<Value> {
    let built = tuple::new_uninitialized(rt, numbers.len())?;
    for (index, &number) in numbers.iter().enumerate() {
        let value = int::from_i64(rt, number)?;
        // SAFETY: the tuple is private to this loop until it is returned.
        unsafe { tuple::set_initial_item(rt, built, index, value) };
    }
    Ok(built.value(rt))
}

/// The ints of a tuple the Python layer built from [`x_pin`]'s description.
fn tuple_ints(rt: &mut Rt, value: Value) -> PyResult<Vec<i64>> {
    let items = Gc::<Tuple>::exact(value)
        .ok_or_else(|| rt.raise(Exc::TypeError, "bad buffer description"))?;
    (0..tuple::len(items))
        .map(|index| id_arg(rt, tuple::item(items, index)))
        .collect()
}

/// `_x_view(description)`: a memoryview over another interpreter's shared memory, whose
/// `obj` is a `CrossInterpreterBufferView` (CPython's `_memoryview_from_xid`).
fn x_view(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let fields = Gc::<Tuple>::exact(args[0])
        .filter(|fields| tuple::len(*fields) == 9)
        .ok_or_else(|| rt.raise(Exc::TypeError, "bad buffer description"))?;
    let owner = id_arg(rt, tuple::item(fields, 0))?;
    let token = id_arg(rt, tuple::item(fields, 1))?;
    let address = usize::try_from(id_arg(rt, tuple::item(fields, 2))?).unwrap_or(0);
    let len = usize::try_from(id_arg(rt, tuple::item(fields, 3))?).unwrap_or(0);
    let readonly = tuple::item(fields, 4) == Value::TRUE;
    let itemsize = usize::try_from(id_arg(rt, tuple::item(fields, 5))?).unwrap_or(1);
    let format = Gc::<Str>::exact(tuple::item(fields, 6))
        .map(|text| text.to_string())
        .ok_or_else(|| rt.raise(Exc::TypeError, "bad buffer description"))?;
    let shape = tuple_ints(rt, tuple::item(fields, 7))?
        .into_iter()
        .map(|n| usize::try_from(n).unwrap_or(0))
        .collect();
    let strides = tuple_ints(rt, tuple::item(fields, 8))?
        .into_iter()
        .map(|n| isize::try_from(n).unwrap_or(0))
        .collect();
    let released = Arc::new(AtomicBool::new(false));
    SHARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Pin {
            owner,
            token,
            released: Arc::clone(&released),
        });
    let payload = SharedBuffer {
        data: core::ptr::with_exposed_provenance_mut(address),
        len,
        readonly,
        itemsize,
        format,
        shape,
        strides,
        released,
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(&BUFFER_VIEW_TYPE).ok_or_else(|| {
        vm.rt
            .raise(Exc::RuntimeError, "_interpreters is not initialised")
    })?;
    let exporter = native::alloc(&mut vm.rt, ty, payload)?;
    buffer::memoryview(&mut vm.rt, exporter)
}

/// `_interpreters.CrossInterpreterBufferView`, created once per interpreter.
fn buffer_view_type(vm: &mut VmThread) -> PyResult<Value> {
    if let Some(ty) = vm.registered_type(&BUFFER_VIEW_TYPE) {
        return Ok(ty.value(&vm.rt));
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "CrossInterpreterBufferView",
            module: "_interpreters",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    ty.buffer.set(Some(&SHARED_PROCS));
    vm.register_type(&BUFFER_VIEW_TYPE, ty);
    Ok(ty.value(&vm.rt))
}

/// `_x_set_glue(namespace)`: records the `GLUE` namespace for `_interpqueues`.
fn x_set_glue(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&GLUE_NAMESPACE, args[0]);
    Ok(Value::NONE)
}

/// Defines a positional native for the glue namespace.
const fn primitive(
    name: &'static str,
    count: u16,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: count,
            max: count,
            f,
        },
    )
}

/// The Rust primitives the glue calls.
static PRIMITIVES: &[MethodDef] = &[
    primitive("_x_create", 2, x_create),
    primitive("_x_destroy", 1, x_destroy),
    primitive("_x_list", 0, x_list),
    primitive("_x_current", 0, x_current),
    primitive("_x_lookup", 1, x_lookup),
    primitive("_x_incref", 2, x_incref),
    primitive("_x_decref", 1, x_decref),
    primitive("_x_set_handler", 1, x_set_handler),
    primitive("_x_run", 2, x_run),
    primitive("_x_returns_value", 1, x_returns_value),
    primitive("_x_global_names", 1, x_global_names),
    primitive("_x_set_glue", 1, x_set_glue),
    primitive("_x_pin", 1, x_pin),
    primitive("_x_view", 1, x_view),
];

/// The names the module exports from the glue namespace.
const PUBLIC: &[&str] = &[
    "CrossInterpreterBufferView",
    "InterpreterError",
    "InterpreterNotFoundError",
    "NotShareableError",
    "WHENCE_CAPI",
    "WHENCE_LEGACY_CAPI",
    "WHENCE_RUNTIME",
    "WHENCE_STDLIB",
    "WHENCE_UNKNOWN",
    "WHENCE_XI",
    "call",
    "capture_exception",
    "create",
    "decref",
    "destroy",
    "exec",
    "get_config",
    "get_current",
    "get_main",
    "incref",
    "is_running",
    "is_shareable",
    "list_all",
    "new_config",
    "run_func",
    "run_string",
    "set___main___attrs",
    "whence",
];

/// The source and build-time bytecode of a bundled subinterpreter module's Python layer.
pub(crate) struct FrozenGlue {
    name: &'static str,
    filename: &'static str,
    source: &'static str,
    bytecode: &'static [u8],
}

macro_rules! frozen_glue {
    ($name:literal) => {
        FrozenGlue {
            name: $name,
            filename: concat!("<frozen ", $name, ">"),
            source: include_str!(concat!("interp_glue/", $name, ".py")),
            bytecode: include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".x2c")),
        }
    };
}

static GLUE: FrozenGlue = frozen_glue!("_interpreters");

/// The Python layer of `_interpchannels`.
pub(crate) static CHANNELS_GLUE: FrozenGlue = frozen_glue!("_interpchannels");

/// The Python layer of `_interpqueues`.
pub(crate) static QUEUES_GLUE: FrozenGlue = frozen_glue!("_interpqueues");

/// Runs bundled `glue` in a fresh namespace holding `primitives` bound to `module` and the
/// `extra` bindings, then returns that namespace.
pub(crate) fn run_glue(
    vm: &mut VmThread,
    module: Value,
    glue: &FrozenGlue,
    primitives: &'static [MethodDef],
    extra: &[(&'static str, Value)],
) -> PyResult<Gc<Dict>> {
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<Dict>::downcast(namespace).expect("a fresh dict");
    let key = intern::intern_static(&mut vm.rt, "__name__")?;
    let module_name = intern::intern_static(&mut vm.rt, glue.name)?;
    dict::setitem(&mut vm.rt, entries, key, module_name)?;
    let key = intern::intern_static(&mut vm.rt, "__builtins__")?;
    let builtins = vm.builtins();
    dict::setitem(&mut vm.rt, entries, key, builtins)?;
    for def in primitives {
        let function = descr::new_native_function(&mut vm.rt, def, module)?;
        let key = intern::intern_static(&mut vm.rt, def.name)?;
        dict::setitem(&mut vm.rt, entries, key, function)?;
    }
    for &(binding, value) in extra {
        let key = intern::intern_static(&mut vm.rt, binding)?;
        dict::setitem(&mut vm.rt, entries, key, value)?;
    }
    let builtins = Gc::<Dict>::downcast(builtins).expect("the builtins namespace is a dict");
    let key = intern::intern_static(&mut vm.rt, "compile")?;
    let compile = dict::lookup(&mut vm.rt, builtins, key)?.ok_or_else(|| {
        vm.rt
            .raise(Exc::RuntimeError, "builtins.compile is missing")
    })?;
    let key = intern::intern_static(&mut vm.rt, "exec")?;
    let exec = dict::lookup(&mut vm.rt, builtins, key)?
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "builtins.exec is missing"))?;
    let code = if crate::scope::can_use_frozen_glue(vm, compile, exec) {
        // SAFETY: frozen_glue! only includes the verified images written by build_interp_glue.
        let blob = unsafe { compiler::cache::Blob::from_embedded(glue.bytecode) };
        vm.load_blob(blob)?.value(&vm.rt)
    } else {
        // Preserve compile's audit event, inherited flags and any replacements of either
        // builtin by taking the original source path when compilation is observable.
        let text = string::from_str(&mut vm.rt, glue.source)?;
        let filename = string::from_str(&mut vm.rt, glue.filename)?;
        let mode = intern::intern_static(&mut vm.rt, "exec")?;
        call::call(&mut vm.rt, compile, &[text, filename, mode], Value::NONE)?
    };
    call::call(&mut vm.rt, exec, &[code, namespace], Value::NONE)?;
    Ok(entries)
}

/// Copies `names` from the glue namespace into `module`.
pub(crate) fn export(
    vm: &mut VmThread,
    module: Value,
    namespace: Gc<Dict>,
    names: &'static [&'static str],
) -> PyResult<()> {
    for &name in names {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let value = dict::lookup(&mut vm.rt, namespace, key)?
            .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, format!("glue lacks {name}")))?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(())
}

/// The `GLUE` namespace of `vm`'s `_interpreters`, importing it first if needed.
pub(crate) fn glue(vm: &mut VmThread) -> PyResult<Gc<Dict>> {
    if vm.state(&GLUE_NAMESPACE).is_unbound() {
        let name = intern::intern_static(&mut vm.rt, "_interpreters")?;
        vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, small(0))?;
    }
    Gc::<Dict>::downcast(vm.state(&GLUE_NAMESPACE)).ok_or_else(|| {
        vm.rt
            .raise(Exc::RuntimeError, "_interpreters did not initialise")
    })
}

/// Creates `_interpreters`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    registry::set_viewed_check(shared_viewed);
    let module = crate::module::new(vm, "_interpreters")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides primitive operations to manage Python interpreters.\nThe 'interpreters' module provides a more convenient interface.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let view_type = buffer_view_type(vm)?;
    let namespace = run_glue(
        vm,
        module,
        &GLUE,
        PRIMITIVES,
        &[("CrossInterpreterBufferView", view_type)],
    )?;
    export(vm, module, namespace, PUBLIC)?;
    Ok(module)
}

#[cfg(test)]
mod tests {
    use super::{XiData, returns_value};
    use abi::{Ins, Op};

    #[test]
    fn return_scan_skips_operand_words_and_finds_value_returns() {
        let none_only = [Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)];
        assert!(!returns_value(&none_only));
        let value = [Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 1, 0)];
        assert!(returns_value(&value));
    }

    #[test]
    fn wire_values_compare_structurally() {
        let left = XiData::Tuple(vec![XiData::None, XiData::Text("a".to_owned())]);
        assert_eq!(left.clone(), left);
        assert_ne!(left, XiData::Tuple(Vec::new()));
    }
}
