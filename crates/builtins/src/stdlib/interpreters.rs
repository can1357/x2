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

/// The interpreter a native function runs in.
const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native module functions receive the `Rt` prefix of their `VmThread`.
    unsafe { VmThread::from_rt(rt) }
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
                }
            }
            None => crate::InstallOptions::default(),
        };
        crate::install_with_options(child, &options)?;
        registry::run_new_interpreter_hook(child);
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
    let vm = vm(rt);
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
    let vm = vm(rt);
    match registry::destroy(vm, id) {
        Ok(()) => Ok(small(0)),
        Err(error) => status(&mut vm.rt, error),
    }
}

/// `_x_list()`: `[(id, whence), ...]`, the main interpreter first.
fn x_list(rt: &mut Rt, _module: Value, _args: &[Value]) -> PyResult<Value> {
    let all = registry::list(vm(rt));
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
    let vm = vm(rt);
    let id = registry::id_of(vm);
    let whence = registry::lookup(vm, id).map_or(registry::WHENCE_UNKNOWN, |info| info.whence);
    tuple::from_slice(&mut vm.rt, &[small(id), small(whence)])
}

/// `_x_lookup(id)`: `None`, or `(whence, config, running)`.
fn x_lookup(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    let Some(info) = registry::lookup(vm(rt), id) else {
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
    let found = registry::incref(vm(rt), id, args[1] == Value::TRUE);
    Ok(if found { Value::TRUE } else { Value::FALSE })
}

/// `_x_decref(id)`: 0, or the [`status`] code of a destruction it triggered.
fn x_decref(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, args[0])?;
    let vm = vm(rt);
    match registry::decref(vm, id) {
        Ok(true) => Ok(small(0)),
        Ok(false) => Ok(small(1)),
        Err(error) => status(&mut vm.rt, error),
    }
}

/// `_x_set_handler((target, call_prepare, call_finish, call_failed))`: records this
/// interpreter's target-side request handlers.
fn x_set_handler(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    vm(rt).set_state(&HANDLER, args[0]);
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
    let vm = vm(rt);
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
    while let Some(word) = words.get(offset) {
        offset += 1;
        let Some(op) = word.op() else {
            continue;
        };
        if op == Op::WIDE {
            continue;
        }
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
static SHARED_PROCS: BufferProcs = BufferProcs { get: shared_export };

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
    let vm = vm(rt);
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
    let vm = vm(rt);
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
    vm(rt).set_state(&GLUE_NAMESPACE, args[0]);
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

/// Runs `source` as module `name`'s glue: a fresh namespace holding `primitives` (bound to
/// `module`) and `extra` bindings; returns the namespace.
pub(crate) fn run_glue(
    vm: &mut VmThread,
    module: Value,
    name: &'static str,
    source: &'static str,
    primitives: &'static [MethodDef],
    extra: &[(&'static str, Value)],
) -> PyResult<Gc<Dict>> {
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<Dict>::downcast(namespace).expect("a fresh dict");
    let key = intern::intern_static(&mut vm.rt, "__name__")?;
    let module_name = intern::intern_static(&mut vm.rt, name)?;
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
    let text = string::from_str(&mut vm.rt, source)?;
    let filename = string::from_str(&mut vm.rt, &format!("<frozen {name}>"))?;
    let mode = intern::intern_static(&mut vm.rt, "exec")?;
    let code = call::call(&mut vm.rt, compile, &[text, filename, mode], Value::NONE)?;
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
        "_interpreters",
        GLUE,
        PRIMITIVES,
        &[("CrossInterpreterBufferView", view_type)],
    )?;
    export(vm, module, namespace, PUBLIC)?;
    Ok(module)
}

/// The Python layer of `_interpreters`; see the module docs.
const GLUE: &str = r#"
import sys as _sys

_builtin_exec = exec
_is_callable = callable
_FunctionType = type(lambda: None)
_CodeType = type((lambda: None).__code__)
_INT64_MAX = (1 << 63) - 1

WHENCE_UNKNOWN = 0
WHENCE_RUNTIME = 1
WHENCE_LEGACY_CAPI = 2
WHENCE_CAPI = 3
WHENCE_XI = 4
WHENCE_STDLIB = 5


class InterpreterError(Exception):
    """A cross-interpreter operation failed"""


class InterpreterNotFoundError(InterpreterError):
    """An interpreter was not found"""


class NotShareableError(TypeError):
    pass


InterpreterError.__module__ = 'concurrent.interpreters'
InterpreterNotFoundError.__module__ = 'concurrent.interpreters'
NotShareableError.__module__ = 'concurrent.interpreters'




def _type_name(obj):
    return 'None' if obj is None else type(obj).__name__


def _id_value(idobj):
    try:
        index = type(idobj).__index__
    except AttributeError:
        raise TypeError(
            f'interpreter ID must be an int, got {type(idobj).__name__}') from None
    value = index(idobj)
    if value > _INT64_MAX or value < -_INT64_MAX - 1:
        raise OverflowError('int too big to convert')
    if value < 0:
        raise ValueError(f'interpreter ID must be a non-negative int, got {idobj!r}')
    return value


def _resolve(idobj, restricted, op):
    value = _id_value(idobj)
    info = _x_lookup(value)
    if info is None:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')
    if restricted and info[0] != WHENCE_STDLIB:
        raise InterpreterError(f'cannot {op} unrecognized interpreter {idobj!r}')
    return value, info


# configs

_FIELDS = ('use_main_obmalloc', 'allow_fork', 'allow_exec', 'allow_threads',
           'allow_daemon_threads', 'check_multi_interp_extensions')
_NAMED = {
    'isolated': (False, False, False, True, False, True, 'own'),
    'legacy': (True, True, True, True, True, False, 'shared'),
    'empty': (False, False, False, False, False, False, 'default'),
}


def _named(name):
    if name is not None:
        name.encode('utf-8')
    if name is None or name == '' or name == 'default':
        name = 'isolated'
    try:
        return list(_NAMED[name])
    except KeyError:
        raise ValueError(f"unsupported config name '{name}'") from None


def _update(config, mapping, missing_allowed):
    rest = dict(mapping)
    for index, field in enumerate(_FIELDS):
        if field in rest:
            item = rest.pop(field)
            if item is not True and item is not False:
                raise TypeError(f'invalid config type: {field}')
            config[index] = item
        elif not missing_allowed:
            raise ValueError(f'missing config key: {field}')
    if 'gil' in rest:
        item = rest.pop('gil')
        if not isinstance(item, str):
            raise TypeError('invalid config type: gil')
        if item not in ('default', 'shared', 'own'):
            raise ValueError(f"unsupported interpreter config .gil value '{item}'")
        config[6] = item
    elif not missing_allowed:
        raise ValueError('missing config key: gil')
    if len(rest) == 1:
        raise ValueError(f'config dict has 1 extra item ({rest!r})')
    if rest:
        raise ValueError(f'config dict has {len(rest)} extra items ({rest!r})')
    return config


def _namespace(config):
    import types
    ns = types.SimpleNamespace()
    for field, value in zip(_FIELDS, config):
        setattr(ns, field, value)
    ns.gil = config[6]
    return ns


def _config_from(configobj):
    if configobj is None:
        return _named(None)
    if isinstance(configobj, str):
        return _named(configobj)
    try:
        mapping = configobj.__dict__
    except AttributeError:
        raise TypeError(f'bad config {configobj!r}') from None
    if not isinstance(mapping, dict):
        raise TypeError('dict expected')
    return _update([False] * 6 + ['default'], mapping, False)


def new_config(name='isolated', /, **overrides):
    if not isinstance(name, str):
        raise TypeError(
            f'_interpreters.new_config() argument 1 must be str, not {_type_name(name)}')
    config = _named(name)
    if overrides:
        _update(config, overrides, True)
    return _namespace(config)


# exception snapshots

def _strip_glue(tbexc, seen):
    # C functions leave no frames: drop the frames of this layer and of _interpqueues'.
    if tbexc is None or id(tbexc) in seen:
        return
    seen.add(id(tbexc))
    tbexc.stack[:] = [frame for frame in tbexc.stack
                      if not frame.filename.startswith('<frozen _interp')]
    _strip_glue(tbexc.__cause__, seen)
    _strip_glue(tbexc.__context__, seen)
    for inner in tbexc.exceptions or ():
        _strip_glue(inner, seen)


def _excinfo(exc):
    cls = type(exc)
    try:
        msg = str(exc)
    except BaseException:
        msg = None
    try:
        import traceback
        tbexc = traceback.TracebackException.from_exception(
            exc, save_exc_type=False, lookup_lines=False)
        _strip_glue(tbexc, set())
        display = ''.join(tbexc.format())
        if display.endswith('\n'):
            display = display[:-1]
    except BaseException:
        display = None
    return (cls.__name__, cls.__qualname__, cls.__module__, msg, display)


def _format(info):
    name, qualname, module, msg, _ = info
    qualname = qualname or name
    if module in ('builtins', '__main__'):
        module = None
    if module is not None:
        return f'{module}.{qualname}: {msg}' if msg is not None else f'{module}.{qualname}'
    return f'{qualname}: {msg}' if msg is not None else qualname


def _excinfo_ns(info):
    import types
    name, qualname, module, msg, display = info
    tns = types.SimpleNamespace()
    tns.__name__ = name
    tns.__qualname__ = qualname
    tns.__module__ = module
    ns = types.SimpleNamespace()
    ns.type = tns
    ns.msg = msg
    ns.formatted = _format(info)
    if display is not None:
        ns.errdisplay = display
    return ns


def _apply(info, exctype):
    display = info[4]
    return exctype(display if display is not None else _format(info))


def capture_exception(exc=None):
    if exc is None:
        return None
    if not isinstance(exc, BaseException):
        raise TypeError(f'expected exception, got {exc!r}')
    return _excinfo_ns(_excinfo(exc))


# cross-interpreter data: wire items are (kind, payload) pairs of plain values

_ATOMS = (type(None), bool, int, float, str, bytes)
_registered = {}
_decoders = {}
_decoder_modules = {
    'queue': '_interpqueues',
    'channelid': '_interpchannels',
    'channelend': '_interpchannels',
}
_fake_main_module = None


def _register_xid(cls, tag, encode, decode):
    _registered[cls] = (tag, encode)
    _decoders[tag] = decode


def _is_registered(obj):
    cls = type(obj)
    return (cls in _ATOMS or cls is tuple or cls is memoryview
            or cls in _registered)


def is_shareable(obj):
    return _is_registered(obj)


def _mainfile():
    main = _sys.modules.get('__main__')
    filename = getattr(main, '__file__', None)
    return filename if isinstance(filename, str) else None


def _pickle_item(obj):
    import pickle
    try:
        data = pickle.dumps(obj)
    except BaseException as cause:
        raise NotShareableError('object could not be pickled') from cause
    return (2, (data, _mainfile()))


def _function_item(func):
    if not isinstance(func.__globals__, dict):
        raise TypeError(f'unsupported globals {func.__globals__!r}')
    builtins = func.__builtins__
    if not isinstance(builtins, dict):
        raise TypeError(f'unsupported builtins {builtins!r}')
    if func.__defaults__:
        raise ValueError('defaults not supported')
    if func.__kwdefaults__:
        raise ValueError('keyword defaults not supported')
    if func.__closure__:
        raise ValueError('closures not supported')
    code = func.__code__
    if code.co_freevars:
        raise ValueError('closures not supported')
    globalsns = func.__globals__
    numglobal = numunknown = 0
    numbuiltin = 1
    for name in _x_global_names(code):
        if name in globalsns:
            numglobal += 1
        elif name in builtins:
            numbuiltin += 1
        else:
            numunknown += 1
    if numglobal or (numbuiltin and numunknown):
        raise ValueError('globals not supported')
    import marshal
    return (3, marshal.dumps(code))


def _not_shareable(obj):
    return NotShareableError(f'{obj!r} does not support cross-interpreter data')


def _encode_registered(obj):
    cls = type(obj)
    if cls is int and not -_INT64_MAX - 1 <= obj <= _INT64_MAX:
        raise _not_shareable(obj) from OverflowError('try sending as bytes')
    if cls in _ATOMS:
        return (0, obj)
    if cls is memoryview:
        return (4, _x_pin(obj))
    entry = _registered.get(cls)
    if entry is not None:
        return (5, (entry[0], entry[1](obj)))
    raise _not_shareable(obj)


def _encode(obj, fallback):
    if type(obj) is tuple:
        items = []
        for item in obj:
            try:
                items.append(_encode(item, fallback))
            except NotShareableError as exc:
                raise _not_shareable(obj) from exc
        return (1, tuple(items))
    try:
        return _encode_registered(obj)
    except NotShareableError as exc:
        if not fallback:
            raise
        original = exc
    if isinstance(obj, _FunctionType):
        try:
            return _function_item(obj)
        except Exception:
            pass
    try:
        return _pickle_item(obj)
    except NotShareableError:
        pass
    raise original


def _fake_main(filename):
    global _fake_main_module
    if _fake_main_module is None:
        import runpy
        import types
        module = types.ModuleType('__main__')
        module.__dict__.update(runpy.run_path(filename, run_name='<fake __main__>'))
        _fake_main_module = module
    return _fake_main_module


def _unpickle(data, mainfile):
    import pickle
    try:
        try:
            return pickle.loads(data)
        except AttributeError as exc:
            message = exc.args[0] if exc.args else None
            if (not isinstance(message, str)
                    or not message.startswith("module '__main__' has no attribute '")
                    or mainfile is None):
                raise
            try:
                fake = _fake_main(mainfile)
            except BaseException:
                raise exc from None
            original = _sys.modules.get('__main__')
            _sys.modules['__main__'] = fake
            try:
                return pickle.loads(data)
            except BaseException:
                raise exc from None
            finally:
                _sys.modules['__main__'] = original
    except BaseException as cause:
        raise NotShareableError('object could not be unpickled') from cause


def _make_function(data):
    import marshal
    code = marshal.loads(data)
    main = _sys.modules.get('__main__')
    globalsns = main.__dict__ if main is not None else {}
    if '__builtins__' not in globalsns:
        globalsns['__builtins__'] = __builtins__
    return _FunctionType(code, globalsns)


def _decode(item):
    kind, payload = item
    if kind == 0:
        return payload
    if kind == 1:
        return tuple(_decode(entry) for entry in payload)
    if kind == 2:
        return _unpickle(payload[0], payload[1])
    if kind == 3:
        return _make_function(payload)
    if kind == 4:
        return _x_view(payload)
    tag, data = payload
    decoder = _decoders.get(tag)
    if decoder is None:
        __import__(_decoder_modules[tag])
        decoder = _decoders[tag]
    return decoder(data)


def _share_namespace(ns):
    items = []
    for key, value in ns.items():
        if not isinstance(key, str):
            raise TypeError('bad argument type for built-in operation')
        items.append((str.__str__(key), _encode(value, False)))
    return tuple(items)


# scripts

def _script(obj):
    import marshal
    if isinstance(obj, _CodeType):
        code = obj
    elif isinstance(obj, _FunctionType):
        code = obj.__code__
    else:
        if isinstance(obj, str):
            source = obj
        elif isinstance(obj, (bytes, bytearray)):
            source = bytes(obj)
        else:
            try:
                source = bytes(memoryview(obj))
            except TypeError:
                raise TypeError(f'unsupported script {obj!r}') from None
        return marshal.dumps(compile(source, '<script>', 'exec'))
    if code.co_freevars:
        raise ValueError('closures not supported')
    if (code.co_argcount or code.co_posonlyargcount or code.co_kwonlyargcount
            or code.co_flags & 0x0c):
        raise ValueError('code with args not supported')
    if code.co_flags & 0x3a0 or _x_returns_value(code):
        raise ValueError('code that returns a value is not a script')
    return marshal.dumps(code)


def _check_dict(value, fname, argname):
    if not isinstance(value, dict):
        raise TypeError(
            f"{fname}() argument '{argname}' must be dict, not {_type_name(value)}")


# running in another interpreter

def _run(value, request):
    reply = _x_run(value, request)
    if reply == 1:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')
    if reply == 2:
        raise InterpreterError('interpreter already running')
    tag = reply[0]
    if tag == 'notshareable':
        msg, info = reply[1], reply[2]
        cause = _apply(info, Exception) if info is not None else None
        if msg is None:
            msg = info[3] if info is not None else 'object does not support cross-interpreter data'
        raise NotShareableError(msg) from cause
    if tag == 'error':
        exc = InterpreterError(reply[1])
        if reply[2] is not None:
            exc.__context__ = _apply(reply[2], InterpreterError)
        raise exc
    return reply


def _run_script(value, script, shared):
    items = _share_namespace(shared)
    reply = _run(value, ('exec', items, script))
    if reply[0] == 'exc':
        return _excinfo_ns(reply[1])
    return None


def _target(request):
    op = request[0]
    try:
        ns = _sys.modules['__main__'].__dict__
    except BaseException as exc:
        return ('error', 'failed to get __main__ namespace', _excinfo(exc))
    try:
        for key, item in request[1]:
            ns[key] = _decode(item)
    except BaseException as exc:
        return ('error', 'failed to apply namespace to __main__', _excinfo(exc))
    if op == 'attrs':
        return ('ok', None)
    import marshal
    try:
        code = marshal.loads(request[2])
    except BaseException as exc:
        return ('notshareable', None, _excinfo(exc))
    try:
        _builtin_exec(code, ns, ns)
    except BaseException as exc:
        return ('exc', _excinfo(exc))
    return ('ok', None)


def _call_prepare(request):
    # The call itself is made by Rust with no Python frame, as CPython makes it: frame-less
    # builtins (globals(), dir(), eval()) then see __main__.
    decoded = []
    for label, item, default in (('func', request[1], None),
                                 ('args', request[2], ()),
                                 ('kwargs', request[3], {})):
        if item is None:
            decoded.append(default)
            continue
        try:
            decoded.append(_decode(item))
        except NotShareableError as exc:
            return (('notshareable', f'{label} not shareable', _excinfo(exc)),)
        except BaseException as exc:
            return (('notshareable', None, _excinfo(exc)),)
    func, args, kwargs = decoded
    return (None, func, tuple(args), tuple(kwargs), tuple(kwargs.values()))


def _call_finish(result):
    try:
        return ('ok', _encode(result, True))
    except BaseException as exc:
        return ('notshareable', 'object does not support cross-interpreter data',
                _excinfo(exc))


def _call_failed(exc):
    return ('exc', _excinfo(exc))


# the API

def create(config='isolated', *, reqrefs=False):
    cfg = _config_from(config)
    try:
        return _x_create(tuple(cfg), bool(reqrefs))
    except RuntimeError as failure:
        context = InterpreterError(str(failure))
    try:
        raise context
    except InterpreterError:
        raise InterpreterError('interpreter creation failed')


def destroy(id, *, restrict=False):
    value, info = _resolve(id, restrict, 'destroy')
    status = _x_destroy(value)
    if status == 3:
        raise InterpreterError('cannot destroy the current interpreter')
    if status == 2:
        raise InterpreterError('interpreter running')
    if status == 1:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')


def list_all(*, require_ready=False):
    return _x_list()


def get_current():
    return _x_current()


def get_main():
    return (0, WHENCE_RUNTIME)


def whence(id):
    value = _id_value(id)
    info = _x_lookup(value)
    if info is None:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')
    return info[0]


def is_running(id, *, restrict=False):
    value, info = _resolve(id, restrict, 'check if running for')
    return info[2]


def get_config(id, *, restrict=False):
    if id is None:
        value = _x_current()[0]
        info = _x_lookup(value)
        if restrict and info[0] != WHENCE_STDLIB:
            raise InterpreterError('cannot get the config of unrecognized current interpreter')
    else:
        value, info = _resolve(id, restrict, 'get the config of')
    config = list(info[1])
    config[6] = 'own' if config[6] == 'own' else 'shared'
    return _namespace(config)


def incref(id, *, implieslink=False, restrict=False):
    value, info = _resolve(id, restrict, 'incref')
    _x_incref(value, bool(implieslink))


def decref(id, *, restrict=False):
    value, info = _resolve(id, restrict, 'decref')
    _x_decref(value)


def set___main___attrs(id, updates, *, restrict=False):
    _check_dict(updates, 'set___main___attrs', 'updates')
    value, info = _resolve(id, restrict, 'update __main__ for')
    if not updates:
        raise ValueError('arg 2 must be a non-empty dict')
    _run(value, ('attrs', _share_namespace(updates)))


def exec(id, code, shared={}, *, restrict=False):
    _check_dict(shared, 'exec', 'shared')
    value, info = _resolve(id, restrict, 'exec code for')
    return _run_script(value, _script(code), shared)


def run_string(id, script, shared={}, *, restrict=False):
    if not isinstance(script, str):
        raise TypeError(
            f"run_string() argument 'script' must be str, not {_type_name(script)}")
    _check_dict(shared, 'run_string', 'shared')
    value, info = _resolve(id, restrict, 'run a string in')
    return _run_script(value, _script(script), shared)


def run_func(id, func, shared={}, *, restrict=False):
    _check_dict(shared, 'run_func', 'shared')
    value, info = _resolve(id, restrict, 'run a function in')
    if isinstance(func, _FunctionType):
        code = func.__code__
    elif isinstance(func, _CodeType):
        code = func
    else:
        raise TypeError(
            f'_interpreters.run_func() argument 2 must be a function, not {_type_name(func)}')
    return _run_script(value, _script(code), shared)


def call(id, callable, args=(), kwargs={}, *, preserve_exc=False, restrict=False):
    if not isinstance(args, tuple):
        raise TypeError(f"call() argument 'args' must be tuple, not {_type_name(args)}")
    _check_dict(kwargs, 'call', 'kwargs')
    value, info = _resolve(id, restrict, 'make a call in')
    if not _is_callable(callable):
        raise TypeError(f'expected a callable, got {callable!r}')
    if isinstance(callable, _FunctionType):
        try:
            func_item = _function_item(callable)
        except Exception as cause:
            original = NotShareableError('only stateless functions are shareable')
            original.__cause__ = cause
            try:
                func_item = _pickle_item(callable)
            except Exception:
                raise original from cause
    else:
        try:
            func_item = _pickle_item(callable)
        except Exception:
            raise NotShareableError(f'expected a function, got {callable!r}') from None
    args_item = _encode(args, True) if args else None
    kwargs_item = _encode(kwargs, True) if kwargs else None
    reply = _run(value, ('call', func_item, args_item, kwargs_item))
    if reply[0] == 'exc':
        return (None, _excinfo_ns(reply[1]))
    return (_decode(reply[1]), None)


_x_set_handler((_target, _call_prepare, _call_finish, _call_failed))
_x_set_glue(globals())
"#;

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
