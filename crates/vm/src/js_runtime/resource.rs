//! Explicit resource management: the runtime of `using` and `await using` declarations,
//! `DisposableStack`, `AsyncDisposableStack` and `SuppressedError`.
//!
//! A scope with `using` declarations owns a fresh list, its disposable resource stack, which
//! the compiled code hands to two intrinsics: `JsAddDisposable(stack, value, async)` at each
//! declaration (the dispose method is looked up, checked and captured there, exactly once) and
//! `JsDispose(stack, pending, async)` when the scope exits, `pending` being the exception the
//! scope unwinds with or `undefined`. A stack keeps flat `[value, method, kind]` triples and is
//! disposed last first; each triple is popped before its disposer runs, so a disposer that
//! reenters anything sees a consistent stack and the collector can drop the resource at once.
//! `DisposableStack` and `AsyncDisposableStack` keep the same list in a trailing field (`None`
//! once disposed) and detach it before disposing, so their disposers cannot use them.
//!
//! Disposal is the spec's `DisposeResources`. Errors merge into the completion: the first one
//! replaces a normal completion (the original exception object, re-raised as is), later ones
//! wrap it as `SuppressedError(error, suppressed)`, always built from the intrinsic class. A
//! pending exception that stays unchanged is left to the caller to re-raise. A synchronous
//! disposal never touches promises. An asynchronous one awaits the result of every
//! async-dispose method and awaits once more for `null`/`undefined` declarations, each await
//! being a reaction on a native promise registered through the original
//! `Promise.prototype.then` (a user patch of `then` is never consulted); the rest of the
//! disposal then continues from that promise job. Its awaits are as many as the spec's: when
//! the last step of a scope's disposal is an await, `JsDispose` hands the awaited promise
//! itself to the compiled `await`.

use abi::Value;
use compiler::{CodeFlags, Intrinsic};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, call, descr,
    instance, mro, tuple, typeops,
};

use super::asyncfn::{self, JS_RETURN_SIGNAL_TYPE};
use super::ops_helpers::{get_elem, is_primitive, js_to_string};
use super::promise::{self, JS_PROMISE_PROTO_KEY};
use super::{
    JS_ERROR_TYPE, JS_REFERENCE_ERROR_TYPE, arg, call_this, is_callable, is_js_instance, name,
    new_str, put, registered, symbols, throw, type_error, type_namespace, type_rt, vm_of,
};
use crate::function::Function;
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// JS `SuppressedError` (an `Error` subclass carrying `error` and `suppressed`).
pub(super) static JS_SUPPRESSED_ERROR_TYPE: TypeKey = TypeKey::new("js.SuppressedError");
/// JS `DisposableStack`.
pub(super) static JS_DISPOSABLE_STACK_TYPE: TypeKey = TypeKey::new("js.DisposableStack");
/// JS `AsyncDisposableStack`.
pub(super) static JS_ASYNC_DISPOSABLE_STACK_TYPE: TypeKey = TypeKey::new("js.AsyncDisposableStack");
/// The original `Promise.prototype.then`, captured at installation: the awaits of a disposal
/// (call it as `then(promise, on_fulfilled, on_rejected)`; a user patch is never consulted).
pub(super) static NATIVE_THEN_KEY: StateKey = StateKey::new("js.resource.then");

/// Entry kind bit: the async-dispose hint (the result is awaited).
const ASYNC: i64 = 1;
/// Entry kind bits 1-2, how the method is called: `method.call(value)` (`use`, declarations,
/// and `defer`, whose value is `undefined`).
const CALL_ON_VALUE: i64 = 0;
/// `method(value)` with `this` undefined (`adopt`).
const CALL_WITH_VALUE: i64 = 2;
/// The mask of the call shape.
const SHAPE: i64 = 6;
/// `Symbol.dispose` standing in for a missing `Symbol.asyncDispose`: called on the value, its
/// result ignored, then one await (the spec's closure returning a promise of `undefined`).
const SYNC_FALLBACK: i64 = 4 | ASYNC;
/// Values per stack entry: `[value, method, kind]`; `method` is `undefined` only for a
/// `null`/`undefined` async entry, which only awaits.
const ENTRY: usize = 3;

/// Stack field: the entry list while pending, `None` once disposed or moved, `UNBOUND` in an
/// instance that was never constructed.
const ENTRIES: u32 = 0;
/// `SuppressedError` fields.
const ERROR: u32 = 0;
const SUPPRESSED: u32 = 1;
const MESSAGE: u32 = 2;

/// The record of a suspended asynchronous disposal (a list, so the collector traces it).
const R_ENTRIES: usize = 0;
/// The promise settled when the disposal ends.
const R_PROMISE: usize = 1;
/// The completion kind ([`Completion::encode`]) and its exception.
const R_COMPLETION: usize = 2;
const R_ERROR: usize = 3;
/// [`NEEDS_AWAIT`] and [`HAS_AWAITED`].
const R_FLAGS: usize = 4;
/// An error to merge once the pending await is over (`undefined` when none).
const R_HELD: usize = 5;
/// The two reaction handlers, bound to the record, made once per disposal.
const R_ON_FULFILLED: usize = 6;
const R_ON_REJECTED: usize = 7;
const RECORD_LEN: usize = 8;
const NEEDS_AWAIT: i64 = 1;
const HAS_AWAITED: i64 = 2;

/// A small int value.
const fn small(value: i64) -> Value {
    Value::int(value).expect("small ints are immediate")
}

/// A small int stored by this module (0 if anything else).
const fn small_int(value: Value) -> i64 {
    if value.is_int() { value.as_int() } else { 0 }
}

/// Item `index` of a list, `undefined` past the end.
fn item(items: Gc<List>, index: usize) -> Value {
    list::item_at(items, index).unwrap_or(Value::UNDEFINED)
}

/// A JS function taking `this` (or the class for `__new__`) plus any arguments.
const fn js_method(
    name: &'static str,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f,
        },
    )
}

// ---------------------------------------------------------------------------------------
// Installation.
// ---------------------------------------------------------------------------------------

static JS_ADD_DISPOSABLE: MethodDef = MethodDef::method(
    "_js_add_disposable",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: js_add_disposable,
    },
);
static JS_DISPOSE: MethodDef = MethodDef::method(
    "_js_dispose",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: js_dispose,
    },
);

/// Creates `SuppressedError`, `DisposableStack` and `AsyncDisposableStack`, adds them to the
/// JS globals and installs the `JsAddDisposable` and `JsDispose` intrinsics. Runs after
/// `Error`, `Symbol` and `Promise` exist.
///
/// # Errors
/// Allocation and type-creation failures; `SystemError` when a prerequisite is missing.
pub(super) fn install(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    install_suppressed_error(vm, globals)?;
    for asynchronous in [false, true] {
        install_stack(vm, globals, asynchronous)?;
    }
    let then = match Gc::<Dict>::downcast(vm.state(&JS_PROMISE_PROTO_KEY)) {
        Some(proto) => {
            let key = name(&mut vm.rt, "then")?;
            dict::lookup(&mut vm.rt, proto, key)?
        }
        None => None,
    };
    let Some(then) = then else {
        return Err(vm.rt.raise(
            Exc::SystemError,
            "Promise must exist before DisposableStack",
        ));
    };
    vm.set_state(&NATIVE_THEN_KEY, then);
    for (id, def) in [
        (Intrinsic::JsAddDisposable, &JS_ADD_DISPOSABLE),
        (Intrinsic::JsDispose, &JS_DISPOSE),
    ] {
        let value = descr::new_native_function(&mut vm.rt, def, Value::NONE)?;
        vm.set_intrinsic(id, value);
    }
    Ok(())
}

static SUPPRESSED_ERROR_METHODS: &[MethodDef] = &[
    js_method("__init__", suppressed_init),
    MethodDef::getset("error", get_error, set_error),
    MethodDef::getset("suppressed", get_suppressed, set_suppressed),
    MethodDef::getset("message", get_message, set_message),
];

/// `SuppressedError` stores `error`, `suppressed`, and any own `message` in fields so
/// `Object.keys` does not list them. `SuppressedError.prototype`
/// is a plain object with `constructor`, `name` and `message`: assigning to it never touches
/// the immutable class, and disposal never reads it.
fn install_suppressed_error(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    let error = registered(&mut vm.rt, &JS_ERROR_TYPE)?;
    let mut layout = error.layout();
    layout.fields += 3;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "SuppressedError",
            module: "js",
            doc: Some("The JavaScript SuppressedError class."),
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: SUPPRESSED_ERROR_METHODS,
        },
        &[error],
    )?;
    vm.register_type(&JS_SUPPRESSED_ERROR_TYPE, ty);
    let rt = &mut vm.rt;
    let namespace = type_namespace(ty);
    let class = ty.value(rt);
    let shown = new_str(rt, "SuppressedError")?;
    let empty = new_str(rt, "")?;
    put(rt, namespace, "name", shown)?;
    put(rt, namespace, "length", small(3))?;
    let proto = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(proto).expect("fresh dict");
    put(rt, storage, "constructor", class)?;
    put(rt, storage, "name", shown)?;
    put(rt, storage, "message", empty)?;
    put(rt, namespace, "prototype", proto)?;
    put(rt, globals, "SuppressedError", class)
}

static DISPOSABLE_STACK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: stack_new,
    }),
    js_method("__init__", stack_init),
    js_method("use", sync_use),
    js_method("adopt", sync_adopt),
    js_method("defer", sync_defer),
    js_method("move", sync_move),
    js_method("dispose", sync_dispose),
    MethodDef::getter("disposed", sync_disposed),
];

static ASYNC_DISPOSABLE_STACK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: stack_new,
    }),
    js_method("__init__", stack_init),
    js_method("use", async_use),
    js_method("adopt", async_adopt),
    js_method("defer", async_defer),
    js_method("move", async_move),
    js_method("disposeAsync", async_dispose),
    MethodDef::getter("disposed", async_disposed),
];

/// One stack class. Like the other native classes, the class is its own `prototype` (what
/// `Object.getPrototypeOf` answers for its instances); `dispose`/`disposeAsync` is also stored
/// under `Symbol.dispose`/`Symbol.asyncDispose` (the same descriptor object), and the class
/// carries its `Symbol.toStringTag`.
fn install_stack(vm: &mut VmThread, globals: Gc<Dict>, asynchronous: bool) -> PyResult<()> {
    let (methods, dispose_name) = if asynchronous {
        (ASYNC_DISPOSABLE_STACK_METHODS, "disposeAsync")
    } else {
        (DISPOSABLE_STACK_METHODS, "dispose")
    };
    let type_name = stack_name(asynchronous);
    let base = vm.rt.ty(BuiltinType::Object);
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: type_name,
            module: "js",
            doc: None,
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods,
        },
        &[base],
    )?;
    vm.register_type(stack_key(asynchronous), ty);
    let rt = &mut vm.rt;
    let namespace = type_namespace(ty);
    let class = ty.value(rt);
    put(rt, namespace, "prototype", class)?;
    put(rt, namespace, "length", small(0))?;
    let symbol = symbols::dispose(rt, asynchronous);
    let tag_key = symbols::to_string_tag(rt);
    if symbol.is_unbound() || tag_key.is_unbound() {
        return Err(rt.raise(Exc::SystemError, "Symbol must exist before DisposableStack"));
    }
    let key = name(rt, dispose_name)?;
    let Some(method) = dict::lookup(rt, namespace, key)? else {
        return Err(rt.raise(
            Exc::SystemError,
            "a disposable stack lost its dispose method",
        ));
    };
    dict::setitem(rt, namespace, symbol, method)?;
    let tag = new_str(rt, type_name)?;
    dict::setitem(rt, namespace, tag_key, tag)?;
    put(rt, globals, type_name, class)
}

// ---------------------------------------------------------------------------------------
// Acquisition.
// ---------------------------------------------------------------------------------------

/// `JsAddDisposable(stack, value, async)`: the spec's `AddDisposableResource` for a `using`
/// (`async` false) or `await using` declaration; returns `value` for the binding.
fn js_add_disposable(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let entries = stack_list(rt, args[0])?;
    let value = args[1];
    add_resource(rt, entries, value, args[2] == Value::TRUE)?;
    Ok(value)
}

/// The resource list handed to the intrinsics.
fn stack_list(rt: &mut Rt, stack: Value) -> PyResult<Gc<List>> {
    Gc::<List>::exact(stack).ok_or_else(|| {
        rt.raise(
            Exc::SystemError,
            "a disposable resource stack must be a list",
        )
    })
}

/// Checks `value`, captures its dispose method and pushes it on `entries`. A `null` or
/// `undefined` value pushes nothing for a sync declaration and an await-only entry for an
/// async one.
fn add_resource(rt: &mut Rt, entries: Gc<List>, value: Value, asynchronous: bool) -> PyResult<()> {
    if value.is_undefined() || value.is_none() {
        if asynchronous {
            push(rt, entries, Value::UNDEFINED, Value::UNDEFINED, ASYNC)?;
        }
        return Ok(());
    }
    let (method, kind) = dispose_method(rt, value, asynchronous)?;
    push(rt, entries, value, method, kind)
}

/// `GetDisposeMethod` for an object `value`: `Symbol.asyncDispose` for an async hint, else (or
/// failing that) `Symbol.dispose`; each property is read once.
fn dispose_method(rt: &mut Rt, value: Value, asynchronous: bool) -> PyResult<(Value, i64)> {
    if is_primitive(value) || symbols::is_symbol(rt, value) {
        return Err(type_error(rt, "using: value is not an object"));
    }
    if asynchronous {
        let key = symbols::dispose(rt, true);
        if let Some(method) = method_at(rt, value, key)? {
            return Ok((method, CALL_ON_VALUE | ASYNC));
        }
    }
    let key = symbols::dispose(rt, false);
    match method_at(rt, value, key)? {
        Some(method) if asynchronous => Ok((method, SYNC_FALLBACK)),
        Some(method) => Ok((method, CALL_ON_VALUE)),
        None if asynchronous => Err(type_error(
            rt,
            "using: value has no Symbol.asyncDispose or Symbol.dispose method",
        )),
        None => Err(type_error(rt, "using: value has no Symbol.dispose method")),
    }
}

/// `GetMethod(value, key)`: `None` for `undefined`/`null`, a `TypeError` for anything else
/// that is not callable.
fn method_at(rt: &mut Rt, value: Value, key: Value) -> PyResult<Option<Value>> {
    let method = get_elem(rt, value, key)?;
    if method.is_undefined() || method.is_none() {
        return Ok(None);
    }
    if !is_callable(rt, method) {
        return Err(type_error(rt, "using: dispose method is not a function"));
    }
    Ok(Some(method))
}

fn push(rt: &mut Rt, entries: Gc<List>, value: Value, method: Value, kind: i64) -> PyResult<()> {
    list::append(rt, entries, value)?;
    list::append(rt, entries, method)?;
    list::append(rt, entries, small(kind))
}

// ---------------------------------------------------------------------------------------
// Disposal.
// ---------------------------------------------------------------------------------------

/// The spec's completion record of a disposal.
#[derive(Clone, Copy)]
enum Completion {
    /// No error: a normal, `return` or `break` completion.
    Normal,
    /// The scope's own exception, still unchanged: the caller re-raises it.
    Pending(Value),
    /// A disposer's exception (possibly a `SuppressedError` chain), replacing any pending one.
    Thrown(Value),
}

impl Completion {
    /// The completion of a scope exiting with `pending` (`undefined` for none). A generator's
    /// close (`GeneratorExit`) and an async generator's `return(v)` (`JsReturnSignal`) are
    /// return completions: a disposer error replaces them, a clean disposal lets them go on.
    fn starting(rt: &Rt, pending: Value) -> Self {
        if pending.is_undefined() || is_return_signal(rt, pending) {
            Self::Normal
        } else {
            Self::Pending(pending)
        }
    }

    const fn encode(self) -> (i64, Value) {
        match self {
            Self::Normal => (0, Value::UNDEFINED),
            Self::Pending(exception) => (1, exception),
            Self::Thrown(exception) => (2, exception),
        }
    }

    const fn decode(kind: i64, exception: Value) -> Self {
        match kind {
            1 => Self::Pending(exception),
            2 => Self::Thrown(exception),
            _ => Self::Normal,
        }
    }
}

/// Whether `exception` stands for a return completion rather than a throw.
pub(super) fn is_return_signal(rt: &Rt, exception: Value) -> bool {
    exception.is_heap()
        && (mro::is_subtype(rt.type_of(exception), rt.ty(BuiltinType::GeneratorExit))
            || is_js_instance(rt, exception, &JS_RETURN_SIGNAL_TYPE))
}

/// The state of one disposal (`DisposeResources`' locals).
struct Disposal {
    /// The entries left, popped from the end.
    entries: Gc<List>,
    completion: Completion,
    /// A `null`/`undefined` async entry was skipped and no await happened since.
    needs_await: bool,
    /// An async-dispose method result was awaited.
    has_awaited: bool,
    /// An error to merge once the pending await is over (`undefined` when none): the throw of
    /// a sync fallback, which the spec reports through a rejected promise it awaits.
    held: Value,
}

impl Disposal {
    const fn new(entries: Gc<List>, completion: Completion) -> Self {
        Self {
            entries,
            completion,
            needs_await: false,
            has_awaited: false,
            held: Value::UNDEFINED,
        }
    }
}

/// What a disposal waits for before going on.
enum Wait {
    /// `Await(undefined)`: one job.
    Tick,
    /// The promise of an async-dispose method's result.
    On(Value),
}

/// Runs the disposal up to its end (`None`) or its next await. Every entry is popped before
/// its disposer is called; the list length is read again after every call.
fn run(vm: &mut VmThread, d: &mut Disposal) -> PyResult<Option<Wait>> {
    loop {
        let length = list::len(d.entries);
        if length < ENTRY {
            break;
        }
        let base = length - ENTRY;
        let value = item(d.entries, base);
        let method = item(d.entries, base + 1);
        let kind = small_int(item(d.entries, base + 2));
        if kind & ASYNC == 0 && d.needs_await && !d.has_awaited {
            // The await owed to a skipped `await using x = null` comes before the next sync
            // disposal; the entry stays on the stack for the resumption.
            d.needs_await = false;
            return Ok(Some(Wait::Tick));
        }
        list::truncate(d.entries, base);
        if method.is_undefined() {
            d.needs_await = true;
            continue;
        }
        let outcome = if kind & SHAPE == CALL_WITH_VALUE {
            call_this(&mut vm.rt, method, Value::UNDEFINED, &[value])
        } else {
            call_this(&mut vm.rt, method, value, &[])
        };
        match outcome {
            Ok(_) if kind == SYNC_FALLBACK => {
                d.has_awaited = true;
                return Ok(Some(Wait::Tick));
            }
            Ok(result) if kind & ASYNC != 0 => {
                d.has_awaited = true;
                let awaited = promise::resolved(vm, result)?;
                return Ok(Some(Wait::On(awaited)));
            }
            Ok(_) => {}
            Err(_) => {
                let exception = vm.rt.take_exception();
                if kind == SYNC_FALLBACK && !asyncfn::is_uncatchable(&vm.rt, exception) {
                    d.has_awaited = true;
                    d.held = exception;
                    return Ok(Some(Wait::Tick));
                }
                merge(vm, d, exception)?;
            }
        }
    }
    if d.needs_await && !d.has_awaited {
        d.needs_await = false;
        return Ok(Some(Wait::Tick));
    }
    Ok(None)
}

/// Merges a disposer's `exception` into the completion. `KeyboardInterrupt`, `SystemExit`
/// and the generator signals are never wrapped: one raised by a disposer replaces the
/// completion, and once it is the completion, later JS errors are dropped.
fn merge(vm: &mut VmThread, d: &mut Disposal, exception: Value) -> PyResult<()> {
    let current = d.completion;
    d.completion = match current {
        Completion::Pending(previous) | Completion::Thrown(previous)
            if !asyncfn::is_uncatchable(&vm.rt, exception) =>
        {
            if asyncfn::is_uncatchable(&vm.rt, previous) {
                current
            } else {
                Completion::Thrown(new_suppressed_error(vm, exception, previous)?)
            }
        }
        _ => Completion::Thrown(exception),
    };
    Ok(())
}

/// `new %SuppressedError%(error, suppressed)` (no message) from two caught exceptions.
fn new_suppressed_error(vm: &mut VmThread, error: Value, suppressed: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    let error = promise::unwrap_thrown(rt, error);
    let suppressed = promise::unwrap_thrown(rt, suppressed);
    let ty = registered(rt, &JS_SUPPRESSED_ERROR_TYPE)?;
    let class = ty.value(rt);
    call::call(rt, class, &[error, suppressed], Value::NONE)
}

/// The end of a disposal that never awaited: `undefined`, or the error raised.
fn finish_now(vm: &mut VmThread, completion: Completion) -> PyResult<Value> {
    match completion {
        Completion::Thrown(exception) => Err(vm.raise_propagating(exception)),
        Completion::Normal | Completion::Pending(_) => Ok(Value::UNDEFINED),
    }
}

/// Settles the promise of an asynchronous disposal: fulfilled with `undefined` unless a
/// disposer failed. An uncatchable exception is raised instead of becoming a rejection.
fn settle(vm: &mut VmThread, p: Value, completion: Completion) -> PyResult<()> {
    match completion {
        Completion::Normal | Completion::Pending(_) => promise::fulfill(vm, p, Value::UNDEFINED),
        Completion::Thrown(exception) if asyncfn::is_uncatchable(&vm.rt, exception) => {
            Err(vm.raise_propagating(exception))
        }
        Completion::Thrown(exception) => {
            let reason = promise::unwrap_thrown(&vm.rt, exception);
            promise::reject(vm, p, reason)
        }
    }
}

/// `JsDispose(stack, pending, async)`: disposes a scope's stack.
///
/// Sync: `undefined` unless a disposer failed, which raises (the original exception, or a
/// `SuppressedError` when `pending` or another disposer error came first). Async: `undefined`
/// when the spec awaits nothing (no `await using` declaration was evaluated), else a native
/// promise to await whose rejection is the error to throw instead of `pending`.
fn js_dispose(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let entries = stack_list(&mut vm.rt, args[0])?;
    let completion = Completion::starting(&vm.rt, args[1]);
    let asynchronous = args[2] == Value::TRUE;
    let mut d = Disposal::new(entries, completion);
    let Some(wait) = run(vm, &mut d)? else {
        return finish_now(vm, d.completion);
    };
    if !asynchronous {
        return Err(vm.rt.raise(
            Exc::SystemError,
            "an 'await using' resource reached a synchronous disposal",
        ));
    }
    let last = list::len(d.entries) == 0;
    match wait {
        // The final await of a disposal whose outcome is that await's: the compiled `await`
        // waits on the promise itself.
        Wait::On(awaited) if last && matches!(d.completion, Completion::Normal) => Ok(awaited),
        // A final `Await(undefined)` decides nothing: a settled promise costs the compiled
        // `await` exactly that one job.
        Wait::Tick if last => {
            let held = core::mem::replace(&mut d.held, Value::UNDEFINED);
            if !held.is_undefined() {
                merge(vm, &mut d, held)?;
            }
            let p = promise::new_promise(vm)?;
            settle(vm, p, d.completion)?;
            Ok(p)
        }
        wait => {
            let p = promise::new_promise(vm)?;
            suspend(vm, &d, p, None, wait)?;
            Ok(p)
        }
    }
}

/// Saves the disposal in its record (made on the first suspension) and resumes it from the
/// reaction job of what it waits for.
fn suspend(
    vm: &mut VmThread,
    d: &Disposal,
    p: Value,
    record: Option<Gc<List>>,
    wait: Wait,
) -> PyResult<()> {
    let record = match record {
        Some(record) => record,
        None => new_record(vm, d.entries, p)?,
    };
    save(&mut vm.rt, record, d)?;
    let awaited = match wait {
        Wait::On(awaited) => awaited,
        Wait::Tick => promise::resolved(vm, Value::UNDEFINED)?,
    };
    let then = vm.state(&NATIVE_THEN_KEY);
    let args = [
        awaited,
        item(record, R_ON_FULFILLED),
        item(record, R_ON_REJECTED),
    ];
    call::call(&mut vm.rt, then, &args, Value::NONE)?;
    Ok(())
}

static RESUME_FULFILLED: MethodDef = js_method("disposeFulfilled", resume_fulfilled);
static RESUME_REJECTED: MethodDef = js_method("disposeRejected", resume_rejected);

fn new_record(vm: &mut VmThread, entries: Gc<List>, p: Value) -> PyResult<Gc<List>> {
    let rt = &mut vm.rt;
    let mut slots = [Value::UNDEFINED; RECORD_LEN];
    slots[R_ENTRIES] = entries.value(rt);
    slots[R_PROMISE] = p;
    let record = list::from_slice(rt, &slots)?;
    let on_fulfilled = descr::new_native_function(rt, &RESUME_FULFILLED, record)?;
    let on_rejected = descr::new_native_function(rt, &RESUME_REJECTED, record)?;
    let items = Gc::<List>::exact(record).expect("fresh list");
    list::setitem(rt, items, small(R_ON_FULFILLED as i64), on_fulfilled)?;
    list::setitem(rt, items, small(R_ON_REJECTED as i64), on_rejected)?;
    Ok(items)
}

fn save(rt: &mut Rt, record: Gc<List>, d: &Disposal) -> PyResult<()> {
    let (kind, exception) = d.completion.encode();
    let mut flags = 0;
    if d.needs_await {
        flags |= NEEDS_AWAIT;
    }
    if d.has_awaited {
        flags |= HAS_AWAITED;
    }
    for (index, value) in [
        (R_COMPLETION, small(kind)),
        (R_ERROR, exception),
        (R_FLAGS, small(flags)),
        (R_HELD, d.held),
    ] {
        list::setitem(rt, record, small(index as i64), value)?;
    }
    Ok(())
}

fn load(record: Gc<List>) -> Disposal {
    let entries =
        Gc::<List>::exact(item(record, R_ENTRIES)).expect("a disposal record keeps its stack");
    let flags = small_int(item(record, R_FLAGS));
    Disposal {
        entries,
        completion: Completion::decode(
            small_int(item(record, R_COMPLETION)),
            item(record, R_ERROR),
        ),
        needs_await: flags & NEEDS_AWAIT != 0,
        has_awaited: flags & HAS_AWAITED != 0,
        held: item(record, R_HELD),
    }
}

fn resume_fulfilled(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    resume(vm_of(rt), record, None)
}

fn resume_rejected(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    resume(vm_of(rt), record, Some(arg(args, 0)))
}

/// Goes on with a suspended disposal once its await is over (`rejection` its reason).
fn resume(vm: &mut VmThread, record: Value, rejection: Option<Value>) -> PyResult<Value> {
    let Some(record) = Gc::<List>::exact(record) else {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "a disposal resumed without its record"));
    };
    let mut d = load(record);
    let held = core::mem::replace(&mut d.held, Value::UNDEFINED);
    if !held.is_undefined() {
        merge(vm, &mut d, held)?;
    }
    if let Some(reason) = rejection {
        let exception = promise::wrap_thrown(&mut vm.rt, reason)?;
        merge(vm, &mut d, exception)?;
    }
    let p = item(record, R_PROMISE);
    match run(vm, &mut d)? {
        Some(wait) => suspend(vm, &d, p, Some(record), wait)?,
        None => settle(vm, p, d.completion)?,
    }
    Ok(Value::UNDEFINED)
}

// ---------------------------------------------------------------------------------------
// DisposableStack and AsyncDisposableStack.
// ---------------------------------------------------------------------------------------

fn stack_key(asynchronous: bool) -> &'static TypeKey {
    if asynchronous {
        &JS_ASYNC_DISPOSABLE_STACK_TYPE
    } else {
        &JS_DISPOSABLE_STACK_TYPE
    }
}

const fn stack_name(asynchronous: bool) -> &'static str {
    if asynchronous {
        "AsyncDisposableStack"
    } else {
        "DisposableStack"
    }
}

/// Whether `ty` is one of the stack classes or a subclass of one, and which.
fn stack_kind(rt: &Rt, ty: Gc<Type>) -> Option<bool> {
    [false, true].into_iter().find(|&asynchronous| {
        type_rt(rt, stack_key(asynchronous)).is_some_and(|base| mro::is_subtype(ty, base))
    })
}

/// `new C(...args)` for the stack classes and their subclasses (`None` for any other
/// constructor): a pending stack of `C`. A JS subclass constructor then runs on it (its
/// `super()` reaches the stacks' no-op `__init__`) and may return another object.
///
/// # Errors
/// Allocation failures and errors of a subclass constructor.
pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(ty) = Gc::<Type>::downcast(ctor) else {
        return Ok(None);
    };
    if stack_kind(rt, ty).is_none() {
        return Ok(None);
    }
    let obj = alloc(rt, ty, None)?;
    let init_name = name(rt, "__init__")?;
    let init = Gc::<Str>::exact(init_name).and_then(|text| mro::lookup(ty, text));
    let js_init = init.filter(|init| {
        Gc::<Function>::exact(*init).is_some_and(|f| f.code().has_flags(CodeFlags::JS))
    });
    if let Some(init) = js_init {
        let result = call::call_with_self(rt, init, obj, args, Value::NONE)?;
        if !is_primitive(result) && !symbols::is_symbol(rt, result) {
            return Ok(Some(result));
        }
    }
    Ok(Some(obj))
}

/// A pending stack of class `ty` holding `entries` (a fresh empty list when `None`).
fn alloc(rt: &mut Rt, ty: Gc<Type>, entries: Option<Gc<List>>) -> PyResult<Value> {
    let entries = match entries {
        Some(entries) => entries,
        None => list::with_capacity(rt, 0)?,
    };
    let obj = instance::new(rt, ty)?;
    let entries = entries.value(rt);
    instance::set_field(rt, obj, ENTRIES, entries);
    Ok(obj)
}

/// `__new__`: only `new` constructs a stack (through [`construct`]); a plain call throws.
fn stack_new(rt: &mut Rt, cls: Value, _: &[Value]) -> PyResult<Value> {
    let asynchronous = Gc::<Type>::downcast(cls)
        .and_then(|ty| stack_kind(rt, ty))
        .unwrap_or(false);
    Err(type_error(
        rt,
        format_args!("Constructor {} requires 'new'", stack_name(asynchronous)),
    ))
}

/// `__init__`: the stack is ready once allocated; `super(...)` in a subclass lands here.
const fn stack_init(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// The entry list of the stack `this` (`None` once disposed); a `TypeError` for any other
/// receiver.
fn entries_of(rt: &mut Rt, this: Value, asynchronous: bool) -> PyResult<Option<Gc<List>>> {
    if is_js_instance(rt, this, stack_key(asynchronous)) {
        let entries = instance::field(rt, this, ENTRIES);
        if let Some(entries) = Gc::<List>::exact(entries) {
            return Ok(Some(entries));
        }
        if entries.is_none() {
            return Ok(None);
        }
    }
    Err(type_error(
        rt,
        format_args!("receiver is not a {}", stack_name(asynchronous)),
    ))
}

/// The entry list of a stack that must not be disposed (`ReferenceError` otherwise).
fn pending_entries(rt: &mut Rt, this: Value, asynchronous: bool) -> PyResult<Gc<List>> {
    match entries_of(rt, this, asynchronous)? {
        Some(entries) => Ok(entries),
        None => Err(throw(
            rt,
            &JS_REFERENCE_ERROR_TYPE,
            Exc::NameError,
            format_args!("{} is disposed", stack_name(asynchronous)),
        )),
    }
}

/// `use(value)`: `value`, its dispose method captured now.
fn use_impl(rt: &mut Rt, this: Value, args: &[Value], asynchronous: bool) -> PyResult<Value> {
    let entries = pending_entries(rt, this, asynchronous)?;
    let value = arg(args, 0);
    if value.is_undefined() || value.is_none() {
        if asynchronous {
            push(rt, entries, Value::UNDEFINED, Value::UNDEFINED, ASYNC)?;
        }
        return Ok(value);
    }
    let (method, kind) = dispose_method(rt, value, asynchronous)?;
    // The lookup may have run JS: the resource goes to the list the stack holds now. A stack
    // disposed (or moved) meanwhile holds none, as the spec's fresh capability is never
    // disposed again.
    if let Some(entries) = entries_of(rt, this, asynchronous)? {
        push(rt, entries, value, method, kind)?;
    }
    Ok(value)
}

/// `adopt(value, onDispose)`: `value`; `onDispose(value)` runs at disposal.
fn adopt_impl(rt: &mut Rt, this: Value, args: &[Value], asynchronous: bool) -> PyResult<Value> {
    let entries = pending_entries(rt, this, asynchronous)?;
    let (value, on_dispose) = (arg(args, 0), arg(args, 1));
    if !is_callable(rt, on_dispose) {
        return Err(type_error(rt, "not a function"));
    }
    push(
        rt,
        entries,
        value,
        on_dispose,
        CALL_WITH_VALUE | i64::from(asynchronous),
    )?;
    Ok(value)
}

/// `defer(onDispose)`: `onDispose()` runs at disposal.
fn defer_impl(rt: &mut Rt, this: Value, args: &[Value], asynchronous: bool) -> PyResult<Value> {
    let entries = pending_entries(rt, this, asynchronous)?;
    let on_dispose = arg(args, 0);
    if !is_callable(rt, on_dispose) {
        return Err(type_error(rt, "not a function"));
    }
    push(
        rt,
        entries,
        Value::UNDEFINED,
        on_dispose,
        CALL_ON_VALUE | i64::from(asynchronous),
    )?;
    Ok(Value::UNDEFINED)
}

/// `move()`: a new stack of the base class (never a subclass) taking over the resources;
/// `this` is left disposed.
fn move_impl(rt: &mut Rt, this: Value, asynchronous: bool) -> PyResult<Value> {
    let entries = pending_entries(rt, this, asynchronous)?;
    let ty = registered(rt, stack_key(asynchronous))?;
    let moved = alloc(rt, ty, Some(entries))?;
    instance::set_field(rt, this, ENTRIES, Value::NONE);
    Ok(moved)
}

fn disposed_impl(rt: &mut Rt, this: Value, asynchronous: bool) -> PyResult<Value> {
    Ok(Value::from_bool(
        entries_of(rt, this, asynchronous)?.is_none(),
    ))
}

fn sync_use(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    use_impl(rt, this, args, false)
}

fn sync_adopt(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    adopt_impl(rt, this, args, false)
}

fn sync_defer(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    defer_impl(rt, this, args, false)
}

fn sync_move(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    move_impl(rt, this, false)
}

fn sync_disposed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    disposed_impl(rt, this, false)
}

/// `DisposableStack.prototype.dispose()`: disposes the resources, last first; a second call
/// (or one from a disposer) does nothing.
fn sync_dispose(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let Some(entries) = entries_of(rt, this, false)? else {
        return Ok(Value::UNDEFINED);
    };
    instance::set_field(rt, this, ENTRIES, Value::NONE);
    let vm = vm_of(rt);
    let mut d = Disposal::new(entries, Completion::Normal);
    match run(vm, &mut d)? {
        None => finish_now(vm, d.completion),
        Some(_) => Err(vm
            .rt
            .raise(Exc::SystemError, "a DisposableStack held an async resource")),
    }
}

fn async_use(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    use_impl(rt, this, args, true)
}

fn async_adopt(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    adopt_impl(rt, this, args, true)
}

fn async_defer(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    defer_impl(rt, this, args, true)
}

fn async_move(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    move_impl(rt, this, true)
}

fn async_disposed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    disposed_impl(rt, this, true)
}

/// `AsyncDisposableStack.prototype.disposeAsync()`: a promise of the disposal, each result
/// awaited before the next disposer runs; rejected with a `TypeError` for a bad receiver and
/// fulfilled at once when already disposed.
fn async_dispose(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let p = promise::new_promise(vm)?;
    let entries = match entries_of(&mut vm.rt, this, true) {
        Ok(Some(entries)) => entries,
        Ok(None) => {
            promise::fulfill(vm, p, Value::UNDEFINED)?;
            return Ok(p);
        }
        Err(_) => {
            let reason = promise::caught(vm)?;
            promise::reject(vm, p, reason)?;
            return Ok(p);
        }
    };
    instance::set_field(&vm.rt, this, ENTRIES, Value::NONE);
    let mut d = Disposal::new(entries, Completion::Normal);
    match run(vm, &mut d)? {
        Some(wait) => suspend(vm, &d, p, None, wait)?,
        None => settle(vm, p, d.completion)?,
    }
    Ok(p)
}

// ---------------------------------------------------------------------------------------
// SuppressedError.
// ---------------------------------------------------------------------------------------

/// `new SuppressedError(error, suppressed, message?)` (callable without `new`): an own
/// `message` only when one is given, and no `cause`.
fn suppressed_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let message = arg(args, 2);
    let args_tuple = if message.is_undefined() {
        tuple::from_slice(rt, &[])?
    } else {
        let text = js_to_string(rt, message)?;
        instance::set_field(rt, this, MESSAGE, text);
        tuple::from_slice(rt, &[text])?
    };
    let key = name(rt, "args")?;
    attribute::setattr(rt, this, key, args_tuple)?;
    instance::set_field(rt, this, ERROR, arg(args, 0));
    instance::set_field(rt, this, SUPPRESSED, arg(args, 1));
    Ok(Value::NONE)
}

fn get_message(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = instance::field(rt, this, MESSAGE);
    if value.is_unbound() {
        return new_str(rt, "");
    }
    Ok(value)
}

fn set_message(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    instance::set_field(rt, this, MESSAGE, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

/// Reads a non-enumerable own field of a `SuppressedError`.
pub(super) fn own_field(rt: &Rt, this: Value, key: Value) -> Option<Value> {
    let key = Gc::<objects::string::Str>::exact(key)?;
    let field = if super::str_is(key, "message") {
        MESSAGE
    } else if super::str_is(key, "error") {
        ERROR
    } else if super::str_is(key, "suppressed") {
        SUPPRESSED
    } else {
        return None;
    };
    if !super::is_js_instance(rt, this, &JS_SUPPRESSED_ERROR_TYPE) {
        return None;
    }
    let value = instance::field(rt, this, field);
    (!value.is_unbound()).then_some(value)
}

fn field_value(rt: &Rt, this: Value, index: u32) -> Value {
    match instance::field(rt, this, index) {
        v if v.is_unbound() => Value::UNDEFINED,
        v => v,
    }
}

fn get_error(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field_value(rt, this, ERROR))
}

fn set_error(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    instance::set_field(rt, this, ERROR, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

fn get_suppressed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field_value(rt, this, SUPPRESSED))
}

fn set_suppressed(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    instance::set_field(rt, this, SUPPRESSED, value.unwrap_or(Value::UNBOUND));
    Ok(())
}
