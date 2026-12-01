//! `asyncio.events`: the port of the pinned library's `asyncio/events.py` (ADR 0217, roadmap
//! 3.19).
//!
//! `Handle`, `_ThreadSafeHandle` and `TimerHandle` are `#[native(py, open)]` classes with the
//! upstream `__slots__`; `AbstractServer`, `AbstractEventLoop`, the two policy classes and
//! `_RunningLoop` are Rust classes too, and so are the module's functions except the two that
//! warn through `warnings._deprecated` (whose stack level counts their Python frame):
//! `get_event_loop_policy` and `set_event_loop_policy` stay Python in `events/members.py`,
//! with the coroutine methods of `AbstractServer` and `AbstractEventLoop`, which the Rust
//! classes take from the members' holder classes. `_get_running_loop`, `_set_running_loop`,
//! `get_running_loop` and `get_event_loop` are `_asyncio`'s after the module's
//! `from _asyncio import ...`, as upstream; the Rust ones remain as the `_py_*` aliases.
//!
//! A handle's debug-mode `_source_traceback` starts at the innermost Python frame: the natives
//! that create handles have no frames, so none of them deletes the entries upstream's frames
//! add and then remove.

use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Exc, MethodDef, NativeFn, call as calls, compare, intern, repr, string, tuple};
use objects::compare::RichOp;
use vm::binding::protocol::{self, Name};
use vm::binding::Signature;
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::base_events::BaseEventLoop;
use super::support::{
    self, ModuleFn, bind_name, bind_natives, call, call_method, get, globals, handling, import,
    import_sibling, is_exception, isinstance, kwnames, lookup, names, not_implemented, read, set,
    small, str_tuple, take_holders, truthy, with_block,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.events",
    doc: Some("Event loop and event loop policy."),
    imports: &[],
    natives: &["_asyncio"],
    exec,
};

/// The members file's holder classes, while the Rust classes are built.
static HOLDERS: StateKey = StateKey::new("asyncio.events.holders");
/// `_BaseDefaultEventLoopPolicy._Local`, while `_BaseDefaultEventLoopPolicy` is built.
static LOCAL_CLASS: StateKey = StateKey::new("asyncio.events._Local");

/// The function `name` of the members' holder `class`.
fn held(rt: &mut Rt, class: &'static str, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, class, name)
}

const ALL: &[&str] = &[
    "AbstractEventLoop",
    "AbstractServer",
    "Handle",
    "TimerHandle",
    "get_event_loop_policy",
    "set_event_loop_policy",
    "get_event_loop",
    "set_event_loop",
    "new_event_loop",
    "_set_running_loop",
    "get_running_loop",
    "_get_running_loop",
];

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "contextvars",
    "os",
    "signal",
    "socket",
    "subprocess",
    "sys",
    "threading",
    "warnings",
    "format_helpers",
    "Handle",
    "_ThreadSafeHandle",
    "TimerHandle",
    "AbstractServer",
    "AbstractEventLoop",
    "_AbstractEventLoopPolicy",
    "_BaseDefaultEventLoopPolicy",
    "_event_loop_policy",
    "_lock",
    "_RunningLoop",
    "_running_loop",
    "get_running_loop",
    "_get_running_loop",
    "_set_running_loop",
    "_init_event_loop_policy",
    "_get_event_loop_policy",
    "get_event_loop_policy",
    "_set_event_loop_policy",
    "set_event_loop_policy",
    "get_event_loop",
    "set_event_loop",
    "new_event_loop",
    "_py__get_running_loop",
    "_py__set_running_loop",
    "_py_get_running_loop",
    "_py_get_event_loop",
    "_c__get_running_loop",
    "_c__set_running_loop",
    "_c_get_running_loop",
    "_c_get_event_loop",
];

names! {
    CALLBACK = "_callback";
    ARGS = "_args";
    CANCELLED = "_cancelled";
    LOOP = "_loop";
    SOURCE_TRACEBACK = "_source_traceback";
    REPR = "_repr";
    CONTEXT = "_context";
    LOCK = "_lock";
    WHEN = "_when";
    SCHEDULED = "_scheduled";
    GET_DEBUG = "get_debug";
    DEBUG_ATTR = "_debug";
    DEBUG = "debug";
    COPY_CONTEXT = "copy_context";
    EXTRACT_STACK = "extract_stack";
    GETFRAME = "_getframe";
    FORMAT_CALLBACK_SOURCE = "_format_callback_source";
    CLASS = "__class__";
    DUNDER_NAME = "__name__";
    INSERT = "insert";
    JOIN = "join";
    RUN = "run";
    MESSAGE = "message";
    EXCEPTION = "exception";
    HANDLE = "handle";
    SOURCE_TRACEBACK_KEY = "source_traceback";
    CALL_EXCEPTION_HANDLER = "call_exception_handler";
    INIT = "__init__";
    NEW = "__new__";
    CANCEL = "cancel";
    CANCELLED_METHOD = "cancelled";
    RUN_METHOD = "_run";
    REPR_INFO = "_repr_info";
    EQ = "__eq__";
    TIMER_HANDLE_CANCELLED = "_timer_handle_cancelled";
    CALL_LATER = "call_later";
    CONTEXT_KEYWORD = "context";
    RLOCK = "RLock";
    LOCAL = "_local";
    LOCAL_CLASS_ATTR = "_Local";
    LOOP_FACTORY = "_loop_factory";
    CURRENT_THREAD = "current_thread";
    NAME = "name";
    LOOP_PID = "loop_pid";
    GETPID = "getpid";
    GET_EVENT_LOOP = "get_event_loop";
    SET_EVENT_LOOP = "set_event_loop";
    NEW_EVENT_LOOP = "new_event_loop";
    SET_WAKEUP_FD = "set_wakeup_fd";
    DEFAULT_POLICY = "_DefaultEventLoopPolicy";
}

/// `contextvars.copy_context`, read through the module `contextvars` is when unpatched.
static CONTEXTVARS_COPY_CONTEXT: protocol::Global = protocol::Global::new("contextvars", "copy_context");

globals! { "asyncio.events":
    CONTEXTVARS = "contextvars";
    FORMAT_HELPERS = "format_helpers";
    SYS = "sys";
    THREADING = "threading";
    OS = "os";
    SIGNAL = "signal";
    TIMER_HANDLE = "TimerHandle";
    ABSTRACT_EVENT_LOOP = "AbstractEventLoop";
    ABSTRACT_POLICY = "_AbstractEventLoopPolicy";
    BASE_DEFAULT_POLICY = "_BaseDefaultEventLoopPolicy";
    EVENT_LOOP_POLICY = "_event_loop_policy";
    MODULE_LOCK = "_lock";
    RUNNING_LOOP = "_running_loop";
    GET_RUNNING_LOOP_GLOBAL = "_get_running_loop";
    SET_RUNNING_LOOP_GLOBAL = "_set_running_loop";
    INIT_POLICY_GLOBAL = "_init_event_loop_policy";
    GET_POLICY_GLOBAL = "_get_event_loop_policy";
}

// ── helpers ──────────────────────────────────────────────────────────────────────────────

/// `loop.get_debug()` as a truth value; `BaseEventLoop`'s own reads `_debug` without a call.
pub(super) fn loop_debug(rt: &mut Rt, event_loop: Value) -> PyResult<bool> {
    let found = protocol::method(rt, event_loop, &GET_DEBUG)?;
    let debug = if found.is(BaseEventLoop::PY_GET_DEBUG) {
        get(rt, event_loop, &DEBUG_ATTR)?
    } else {
        found.call(rt, &[], Value::NONE)?
    };
    truthy(rt, debug)
}

/// `format_helpers.extract_stack(f)` for the innermost Python frame (`sys._getframe(0)` seen
/// from a native, which is what `sys._getframe(1)` is from upstream's `Handle.__init__`).
fn extract_stack(rt: &mut Rt, owner: Value) -> PyResult<Value> {
    let sys = SYS.get_for(rt, owner)?;
    let frame = protocol::call_method(rt, sys, &GETFRAME, &[small(0)], Value::NONE)?;
    let helpers = FORMAT_HELPERS.get_for(rt, owner)?;
    protocol::call_method(rt, helpers, &EXTRACT_STACK, &[frame], Value::NONE)
}

/// `format_helpers._format_callback_source(callback, args, debug=debug)`.
fn format_callback_source(rt: &mut Rt, owner: Value, callback: Value, args: Value, debug: bool) -> PyResult<Value> {
    let helpers = FORMAT_HELPERS.get_for(rt, owner)?;
    let names = kwnames(rt, &[&DEBUG])?;
    protocol::call_method(rt, helpers, &FORMAT_CALLBACK_SOURCE, &[callback, args, Value::from_bool(debug)], names)
}

/// A new `str` from Rust text.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    string::from_str(rt, value)
}

/// `str(value)` as Rust text.
fn to_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::to_str(rt, value)?;
    let shown = Gc::<string::Str>::downcast(shown).expect("str() returns a str");
    Ok(format!("{}", *shown))
}

/// `repr(value)` as Rust text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::repr(rt, value)?;
    let shown = Gc::<string::Str>::downcast(shown).expect("repr() returns a str");
    Ok(format!("{}", *shown))
}

/// `callable(*head, *rest, **dict(zip(names, tail)))`: the values passed by keyword come last,
/// named by the `kwnames` tuple (`Value::NONE` for none).
pub(super) fn call_spread(rt: &mut Rt, callable: Value, head: &[Value], rest: &[Value], tail: &[Value], kwnames: Value) -> PyResult<Value> {
    let count = head.len() + rest.len() + tail.len();
    abi::rooted(rt, count, |rt, held| {
        for (index, &value) in head.iter().chain(rest).chain(tail).enumerate() {
            held.set(index, value);
        }
        calls::call(rt, callable, held, kwnames)
    })
}

/// `isinstance(other, TimerHandle)` against the current global of `this`'s module.
fn is_timer_handle(rt: &mut Rt, this: Value, other: Value) -> PyResult<bool> {
    let class = TIMER_HANDLE.get_for(rt, this)?;
    isinstance(rt, other, class)
}

/// `self._when OP other._when` as the comparison's result value.
fn compare_when(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    let mine = get(rt, this, &WHEN)?;
    let theirs = get(rt, other, &WHEN)?;
    compare::rich_compare(rt, mine, theirs, op)
}

// ── construction without a class call ───────────────────────────────────────────────────

/// The slot fields of `Handle` instances, in [`HANDLE_SLOTS`] order, for the class version
/// they were found under: what [`Handle::make`] stores without calling the class.
static HANDLE_PLAN: StateKey = StateKey::new("asyncio.events.handle_plan");
/// [`HANDLE_PLAN`] for `TimerHandle`, whose last two fields are `_when` and `_scheduled`.
static TIMER_PLAN: StateKey = StateKey::new("asyncio.events.timer_plan");

/// The slots `Handle.__init__` sets, in its order.
static HANDLE_SLOTS: [&Name; 7] = [&CONTEXT, &LOOP, &CALLBACK, &ARGS, &CANCELLED, &REPR, &SOURCE_TRACEBACK];
/// The slots of a `TimerHandle`: `Handle`'s, then `_when` and `_scheduled`.
static TIMER_SLOTS: [&Name; 9] = [&CONTEXT, &LOOP, &CALLBACK, &ARGS, &CANCELLED, &REPR, &SOURCE_TRACEBACK, &WHEN, &SCHEDULED];
/// Where a plan keeps the class and its versions, before the fields.
const PLAN_HEAD: usize = 3;

/// The fields of `slots` in instances of `class` when calling `class` allocates an instance
/// and runs the native `init` alone (`type` is its metaclass, `object.__new__` its
/// `__new__`, `init` its `__init__`, and each slot a member of its layout): cached in `plan`
/// for the class version; `None` otherwise (the caller calls the class).
fn construction_plan<const N: usize>(
    rt: &mut Rt,
    plan: &'static StateKey,
    class: Value,
    init: &'static MethodDef,
    slots: &[&'static Name; N],
) -> PyResult<Option<([u32; N], Gc<objects::Type>)>> {
    let Some(ty) = Gc::<objects::Type>::downcast(class) else { return Ok(None) };
    let version = ty.version.get();
    let meta_version = ty.ty().version.get();
    if version == 0 || meta_version == 0 {
        return Ok(None);
    }
    let cached = Gc::<tuple::Tuple>::exact(support::vm_of(rt).state(plan));
    if let Some(cached) = cached
        && tuple::item(cached, 0) == class
        && tuple::item(cached, 1) == small(i64::from(version))
        && tuple::item(cached, 2) == small(i64::from(meta_version))
    {
        let fields = core::array::from_fn(|index| u32::try_from(tuple::item(cached, PLAN_HEAD + index).as_int()).unwrap_or(0));
        return Ok(Some((fields, ty)));
    }
    let type_type = rt.ty(objects::BuiltinType::Type);
    if ty.ty() != type_type {
        return Ok(None);
    }
    let init_key = INIT.get(rt)?;
    let init_key = Gc::<string::Str>::exact(init_key).expect("names are exact strings");
    let found = objects::mro::lookup(ty, init_key);
    if !found.and_then(objects::descr::native_def).is_some_and(|def| core::ptr::eq(def, init)) {
        return Ok(None);
    }
    let new_key = NEW.get(rt)?;
    let new_key = Gc::<string::Str>::exact(new_key).expect("names are exact strings");
    let object = rt.ty(objects::BuiltinType::Object);
    if objects::mro::lookup(ty, new_key) != objects::mro::lookup(object, new_key) {
        return Ok(None);
    }
    let mut entry = [Value::NONE; 12];
    entry[0] = class;
    entry[1] = small(i64::from(version));
    entry[2] = small(i64::from(meta_version));
    let mut fields = [0_u32; N];
    for (index, name) in slots.iter().enumerate() {
        let key = name.get(rt)?;
        let key = Gc::<string::Str>::exact(key).expect("names are exact strings");
        let Some((_, field)) = objects::mro::lookup(ty, key).and_then(objects::descr::member_field) else {
            return Ok(None);
        };
        fields[index] = u32::from(field);
        entry[PLAN_HEAD + index] = small(i64::from(field));
    }
    let made = tuple::from_slice(rt, &entry[..PLAN_HEAD + N])?;
    support::vm_of(rt).set_state(plan, made);
    Ok(Some((fields, ty)))
}

/// `module.name` where `module` is a module global read just now: through `cell` (the same
/// attribute of the module it names, cached on its dict's keys version) when `module` is
/// that module, else through the attribute protocol.
pub(super) fn module_attr(rt: &mut Rt, module: Value, cell: &'static protocol::Global, name: &'static Name) -> PyResult<Value> {
    if cell.module(rt).is_ok_and(|found| found == module) {
        return cell.get(rt);
    }
    get(rt, module, name)
}

/// `contextvars.copy_context()` through `owner`'s module.
fn copy_context(rt: &mut Rt, owner: Value) -> PyResult<Value> {
    let module = CONTEXTVARS.get_for(rt, owner)?;
    let copy = module_attr(rt, module, &CONTEXTVARS_COPY_CONTEXT, &COPY_CONTEXT)?;
    if crate::stdlib::contextvars::is_copy_context(copy) {
        return crate::stdlib::contextvars::copy_current(rt);
    }
    call(rt, copy, &[])
}

/// The fields of `handle` when it is an instance of exactly the class [`Handle::make`] last
/// planned for, at that class version: a `Handle` with slots and no `__dict__`, whose methods
/// are this port's.
pub(super) fn exact_handle(rt: &mut Rt, handle: Value) -> Option<[u32; 7]> {
    let cached = Gc::<tuple::Tuple>::exact(support::vm_of(rt).state(&HANDLE_PLAN))?;
    let ty = rt.type_of(handle);
    if tuple::item(cached, 0) != ty.value(rt) || tuple::item(cached, 1) != small(i64::from(ty.version.get())) {
        return None;
    }
    Some(core::array::from_fn(|index| u32::try_from(tuple::item(cached, PLAN_HEAD + index).as_int()).unwrap_or(0)))
}

/// Stores what `Handle.__init__` stores in the new instance `handle` (its fields `fields`).
/// `debug` is `loop.get_debug()`'s truth when the caller knows it (the loop's own
/// `get_debug`, whose `_debug` it read).
#[expect(clippy::too_many_arguments, reason = "Handle.__init__'s parameters and the debug hint")]
fn fill_handle(rt: &mut Rt, handle: Value, fields: &[u32], callback: Value, args: Value, event_loop: Value, context: Value, debug: Option<bool>) -> PyResult<()> {
    let context = if context.is_none() { copy_context(rt, handle)? } else { context };
    for (&field, value) in fields.iter().zip([context, event_loop, callback, args, Value::FALSE, Value::NONE, Value::NONE]) {
        objects::instance::set_field(rt, handle, field, value);
    }
    let debug = match debug {
        Some(debug) => debug,
        None => loop_debug(rt, event_loop)?,
    };
    if debug {
        let traceback = extract_stack(rt, handle)?;
        objects::instance::set_field(rt, handle, fields[6], traceback);
    }
    Ok(())
}

impl Handle {
    /// `class(callback, args, loop, context)` for `events.Handle`: without the class call when
    /// `class` is this port's `Handle` as built ([`construction_plan`]).
    pub(super) fn make(rt: &mut Rt, class: Value, callback: Value, args: Value, event_loop: Value, context: Value, debug: Option<bool>) -> PyResult<Value> {
        let Some((fields, ty)) = construction_plan(rt, &HANDLE_PLAN, class, Self::PY___INIT__, &HANDLE_SLOTS)? else {
            return call(rt, class, &[callback, args, event_loop, context]);
        };
        let handle = objects::typeops::allocate_instance(rt, ty, &[], Value::NONE)?;
        fill_handle(rt, handle, &fields, callback, args, event_loop, context, debug)?;
        Ok(handle)
    }
}

impl TimerHandle {
    /// `class(when, callback, args, loop, context)` for `events.TimerHandle`, as
    /// [`Handle::make`].
    #[expect(clippy::too_many_arguments, reason = "TimerHandle.__init__'s parameters and the debug hint")]
    pub(super) fn make(rt: &mut Rt, class: Value, when: Value, callback: Value, args: Value, event_loop: Value, context: Value, debug: Option<bool>) -> PyResult<Value> {
        let Some((fields, ty)) = construction_plan(rt, &TIMER_PLAN, class, Self::PY___INIT__, &TIMER_SLOTS)? else {
            return call(rt, class, &[when, callback, args, event_loop, context]);
        };
        let handle = objects::typeops::allocate_instance(rt, ty, &[], Value::NONE)?;
        fill_handle(rt, handle, &fields[..7], callback, args, event_loop, context, debug)?;
        objects::instance::set_field(rt, handle, fields[7], when);
        objects::instance::set_field(rt, handle, fields[8], Value::FALSE);
        Ok(handle)
    }
}

// ── Handle ───────────────────────────────────────────────────────────────────────────────

/// `asyncio.events.Handle`.
pub(crate) struct Handle;

#[native(py, open, module = "asyncio.events", firstlineno = 34,
         fields = ["_args", "_callback", "_cancelled", "_context", "_loop", "_repr", "_source_traceback"],
         doc = "Object returned by callback registration methods.")]
impl Handle {
    #[native(attr)]
    fn __slots__(rt: &mut Rt) -> PyResult<Value> {
        str_tuple(rt, &["_callback", "_args", "_cancelled", "_loop", "_source_traceback", "_repr", "__weakref__", "_context"])
    }

    #[native(signature = "(self, callback, args, loop, context=None)")]
    fn __init__(this: This, rt: &mut Rt, callback: Value, args: Value, event_loop: Value, context: Option<Value>) -> PyResult<()> {
        Self::init(rt, this.value(), callback, args, event_loop, context.unwrap_or(Value::NONE))
    }

    fn _repr_info(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::repr_info(rt, this.value())
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let cached = get(rt, this, &REPR)?;
        if !cached.is_none() {
            return Ok(cached);
        }
        let found = protocol::method(rt, this, &REPR_INFO)?;
        let info = if found.is(Self::PY__REPR_INFO) {
            Self::repr_info(rt, this)?
        } else if found.is(TimerHandle::PY__REPR_INFO) {
            TimerHandle::repr_info(rt, this)?
        } else {
            found.call(rt, &[], Value::NONE)?
        };
        let space = text(rt, " ")?;
        let joined = protocol::call_method(rt, space, &JOIN, &[info], Value::NONE)?;
        let joined = to_text(rt, joined)?;
        text(rt, &format!("<{joined}>"))
    }

    fn get_context(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &CONTEXT)
    }

    fn cancel(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::cancel_handle(rt, this.value())
    }

    fn cancelled(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &CANCELLED)
    }

    fn _run(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::run(rt, this.value())
    }
}

impl Handle {
    /// `Handle.__init__`.
    pub(super) fn init(rt: &mut Rt, this: Value, callback: Value, args: Value, event_loop: Value, context: Value) -> PyResult<()> {
        let context = if context.is_none() {
            let module = CONTEXTVARS.get_for(rt, this)?;
            protocol::call_method(rt, module, &COPY_CONTEXT, &[], Value::NONE)?
        } else {
            context
        };
        set(rt, this, &CONTEXT, context)?;
        set(rt, this, &LOOP, event_loop)?;
        set(rt, this, &CALLBACK, callback)?;
        set(rt, this, &ARGS, args)?;
        set(rt, this, &CANCELLED, Value::FALSE)?;
        set(rt, this, &REPR, Value::NONE)?;
        let event_loop = get(rt, this, &LOOP)?;
        let traceback = if loop_debug(rt, event_loop)? { extract_stack(rt, this)? } else { Value::NONE };
        set(rt, this, &SOURCE_TRACEBACK, traceback)
    }

    /// `Handle._repr_info`.
    fn repr_info(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let class = get(rt, this, &CLASS)?;
        let name = get(rt, class, &DUNDER_NAME)?;
        let info = list::from_slice(rt, &[name])?;
        let items = Gc::<List>::exact(info).expect("a new list");
        let cancelled = get(rt, this, &CANCELLED)?;
        if truthy(rt, cancelled)? {
            let word = text(rt, "cancelled")?;
            list::append(rt, items, word)?;
        }
        let callback = get(rt, this, &CALLBACK)?;
        if !callback.is_none() {
            let args = get(rt, this, &ARGS)?;
            let event_loop = get(rt, this, &LOOP)?;
            let debug = loop_debug(rt, event_loop)?;
            let source = format_callback_source(rt, this, callback, args, debug)?;
            list::append(rt, items, source)?;
        }
        let traceback = get(rt, this, &SOURCE_TRACEBACK)?;
        if truthy(rt, traceback)? {
            let last = small(-1);
            let frame = objects::container::getitem(rt, traceback, last)?;
            let file = objects::container::getitem(rt, frame, small(0))?;
            let file = to_text(rt, file)?;
            let line = objects::container::getitem(rt, frame, small(1))?;
            let line = to_text(rt, line)?;
            let created = text(rt, &format!("created at {file}:{line}"))?;
            list::append(rt, items, created)?;
        }
        Ok(info)
    }

    /// `Handle.cancel`.
    fn cancel_handle(rt: &mut Rt, this: Value) -> PyResult<()> {
        let cancelled = get(rt, this, &CANCELLED)?;
        if !truthy(rt, cancelled)? {
            set(rt, this, &CANCELLED, Value::TRUE)?;
            let event_loop = get(rt, this, &LOOP)?;
            if loop_debug(rt, event_loop)? {
                // Keep a representation in debug mode to keep callback and
                // parameters. For example, to log the warning
                // "Executing <Handle...> took 2.5 second"
                let shown = repr::repr(rt, this)?;
                set(rt, this, &REPR, shown)?;
            }
            set(rt, this, &CALLBACK, Value::NONE)?;
            set(rt, this, &ARGS, Value::NONE)?;
        }
        Ok(())
    }

    /// `Handle._run`.
    pub(super) fn run(rt: &mut Rt, this: Value) -> PyResult<()> {
        let direct = exact_handle(rt, this)
            .map(|fields| [fields[0], fields[2], fields[3]].map(|field| objects::instance::field(rt, this, field)))
            .filter(|values| values.iter().all(|value| !value.is_unbound()));
        let (context, callback, args) = match direct {
            Some([context, callback, args]) => (context, callback, args),
            // A deleted slot raises as the attribute read does.
            None => (get(rt, this, &CONTEXT)?, get(rt, this, &CALLBACK)?, get(rt, this, &ARGS)?),
        };
        let outcome = match Gc::<tuple::Tuple>::exact(args) {
            Some(items) if crate::stdlib::contextvars::is_context(rt, context) && !crate::stdlib::contextvars::is_entered(rt, context) => {
                // `Context.run(callback, *args)` without the method call.
                let previous = crate::stdlib::contextvars::run_enter(support::vm_of(rt), context);
                abi::rooted(rt, 1, |rt, held| {
                    held.set(0, previous);
                    let result = calls::call(rt, callback, tuple::as_slice(&items), Value::NONE);
                    let previous = held[0];
                    crate::stdlib::contextvars::run_exit(support::vm_of(rt), previous);
                    result
                })
            }
            Some(items) => {
                let found = protocol::method(rt, context, &RUN)?;
                let len = tuple::len(items);
                abi::rooted(rt, len + 1, |rt, held| {
                    held.set(0, callback);
                    for index in 0..len {
                        held.set(index + 1, tuple::item(items, index));
                    }
                    found.call(rt, held, Value::NONE)
                })
            }
            None => {
                // `*self._args` of another iterable.
                let items = objects::typeops::sequence_tuple(rt, args)?;
                let items = Gc::<tuple::Tuple>::exact(items).expect("a tuple");
                let found = protocol::method(rt, context, &RUN)?;
                let len = tuple::len(items);
                abi::rooted(rt, len + 1, |rt, held| {
                    held.set(0, callback);
                    for index in 0..len {
                        held.set(index + 1, tuple::item(items, index));
                    }
                    found.call(rt, held, Value::NONE)
                })
            }
        };
        if outcome.is_ok() {
            return Ok(());
        }
        let exc = rt.take_exception();
        if is_exception(rt, exc, Exc::SystemExit) || is_exception(rt, exc, Exc::KeyboardInterrupt) {
            return Err(rt.raise_value(exc));
        }
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, exc);
            handling(rt, exc, |rt| Self::report(rt, this, roots[0]))
        })
    }

    /// The `except BaseException as exc:` clause of `Handle._run`.
    fn report(rt: &mut Rt, this: Value, exc: Value) -> PyResult<()> {
        let callback = get(rt, this, &CALLBACK)?;
        let args = get(rt, this, &ARGS)?;
        let event_loop = get(rt, this, &LOOP)?;
        let debug = loop_debug(rt, event_loop)?;
        let source = format_callback_source(rt, this, callback, args, debug)?;
        let source = to_text(rt, source)?;
        let message = text(rt, &format!("Exception in callback {source}"))?;
        let context = dict::new(rt)?;
        let entries = Gc::<Dict>::exact(context).expect("a new dict");
        let key = MESSAGE.get(rt)?;
        dict::setitem(rt, entries, key, message)?;
        let key = EXCEPTION.get(rt)?;
        dict::setitem(rt, entries, key, exc)?;
        let key = HANDLE.get(rt)?;
        dict::setitem(rt, entries, key, this)?;
        let traceback = get(rt, this, &SOURCE_TRACEBACK)?;
        if truthy(rt, traceback)? {
            let key = SOURCE_TRACEBACK_KEY.get(rt)?;
            dict::setitem(rt, entries, key, traceback)?;
        }
        let event_loop = get(rt, this, &LOOP)?;
        call_method(rt, event_loop, &CALL_EXCEPTION_HANDLER, &[context]).map(drop)
    }
}

/// `super().name(*args)` from the method `def` of `class`.
fn super_call(
    rt: &mut Rt,
    class: &'static vm::binding::PyOpenClass,
    def: &'static MethodDef,
    this: Value,
    name: &'static Name,
    args: &[Value],
) -> PyResult<Value> {
    let found = protocol::super_method(rt, class, def, this, name)?;
    found.call(rt, args, Value::NONE)
}

/// `asyncio.events._ThreadSafeHandle`.
pub(crate) struct ThreadSafeHandle;

#[native(py, open, module = "asyncio.events", name = "_ThreadSafeHandle", firstlineno = 114, bases = [Handle], fields = ["_lock"])]
impl ThreadSafeHandle {
    #[native(attr)]
    fn __slots__(rt: &mut Rt) -> PyResult<Value> {
        str_tuple(rt, &["_lock"])
    }

    #[native(signature = "(self, callback, args, loop, context=None)")]
    fn __init__(this: This, rt: &mut Rt, callback: Value, args: Value, event_loop: Value, context: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let context = context.unwrap_or(Value::NONE);
        let found = protocol::super_method(rt, Self::PY, Self::PY___INIT__, this, &INIT)?;
        if found.is(Handle::PY___INIT__) {
            Handle::init(rt, this, callback, args, event_loop, context)?;
        } else {
            found.call(rt, &[callback, args, event_loop, context], Value::NONE)?;
        }
        let threading = THREADING.get_for(rt, this)?;
        let lock = protocol::call_method(rt, threading, &RLOCK, &[], Value::NONE)?;
        set(rt, this, &LOCK, lock)
    }

    fn cancel(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let lock = get(rt, this, &LOCK)?;
        let result = with_block(rt, lock, |rt| super_call(rt, Self::PY, Self::PY_CANCEL, this, &CANCEL, &[]))?;
        Ok(result.unwrap_or(Value::NONE))
    }

    fn cancelled(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let lock = get(rt, this, &LOCK)?;
        let result = with_block(rt, lock, |rt| super_call(rt, Self::PY, Self::PY_CANCELLED, this, &CANCELLED_METHOD, &[]))?;
        Ok(result.unwrap_or(Value::NONE))
    }

    fn _run(this: This, rt: &mut Rt) -> PyResult<Value> {
        // The event loop checks for cancellation without holding the lock
        // It is possible that the handle is cancelled after the check
        // but before the callback is called so check it again after acquiring
        // the lock and return without calling the callback if it is cancelled.
        let this = this.value();
        let lock = get(rt, this, &LOCK)?;
        let result = with_block(rt, lock, |rt| {
            let cancelled = get(rt, this, &CANCELLED)?;
            if truthy(rt, cancelled)? {
                return Ok(Value::NONE);
            }
            let found = protocol::super_method(rt, Self::PY, Self::PY__RUN, this, &RUN_METHOD)?;
            if found.is(Handle::PY__RUN) {
                return Handle::run(rt, this).map(|()| Value::NONE);
            }
            found.call(rt, &[], Value::NONE)
        })?;
        Ok(result.unwrap_or(Value::NONE))
    }
}

/// `asyncio.events.TimerHandle`.
pub(crate) struct TimerHandle;

#[native(py, open, module = "asyncio.events", firstlineno = 141, bases = [Handle], fields = ["_scheduled", "_when"],
         doc = "Object returned by timed callback registration methods.")]
impl TimerHandle {
    #[native(attr)]
    fn __slots__(rt: &mut Rt) -> PyResult<Value> {
        let scheduled = intern::intern_static(rt, "_scheduled")?;
        let when = intern::intern_static(rt, "_when")?;
        list::from_slice(rt, &[scheduled, when])
    }

    #[native(signature = "(self, when, callback, args, loop, context=None)")]
    fn __init__(this: This, rt: &mut Rt, when: Value, callback: Value, args: Value, event_loop: Value, context: Option<Value>) -> PyResult<()> {
        Self::init(rt, this.value(), when, callback, args, event_loop, context.unwrap_or(Value::NONE))
    }

    fn _repr_info(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::repr_info(rt, this.value())
    }

    fn __hash__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let when = get(rt, this.value(), &WHEN)?;
        let hash = objects::hashing::hash(rt, when)?;
        objects::int::from_i64(rt, hash)
    }

    #[native(signature = "(self, other)")]
    fn __lt__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        let this = this.value();
        if is_timer_handle(rt, this, other)? {
            return compare_when(rt, this, other, RichOp::Lt);
        }
        Ok(Value::NOT_IMPLEMENTED)
    }

    #[native(signature = "(self, other)")]
    fn __le__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        let this = this.value();
        if is_timer_handle(rt, this, other)? {
            let less = compare_when(rt, this, other, RichOp::Lt)?;
            if truthy(rt, less)? {
                return Ok(less);
            }
            return protocol::call_method(rt, this, &EQ, &[other], Value::NONE);
        }
        Ok(Value::NOT_IMPLEMENTED)
    }

    #[native(signature = "(self, other)")]
    fn __gt__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        let this = this.value();
        if is_timer_handle(rt, this, other)? {
            return compare_when(rt, this, other, RichOp::Gt);
        }
        Ok(Value::NOT_IMPLEMENTED)
    }

    #[native(signature = "(self, other)")]
    fn __ge__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        let this = this.value();
        if is_timer_handle(rt, this, other)? {
            let greater = compare_when(rt, this, other, RichOp::Gt)?;
            if truthy(rt, greater)? {
                return Ok(greater);
            }
            return protocol::call_method(rt, this, &EQ, &[other], Value::NONE);
        }
        Ok(Value::NOT_IMPLEMENTED)
    }

    #[native(signature = "(self, other)")]
    fn __eq__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        let this = this.value();
        if !is_timer_handle(rt, this, other)? {
            return Ok(Value::NOT_IMPLEMENTED);
        }
        // `a == b and c == d and ...`: the first false operand, else the last.
        let mut result = Value::TRUE;
        for name in [&WHEN, &CALLBACK, &ARGS, &CANCELLED] {
            let mine = get(rt, this, name)?;
            let theirs = get(rt, other, name)?;
            result = compare::rich_compare(rt, mine, theirs, RichOp::Eq)?;
            if !truthy(rt, result)? {
                return Ok(result);
            }
        }
        Ok(result)
    }

    fn cancel(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let cancelled = get(rt, this, &CANCELLED)?;
        if !truthy(rt, cancelled)? {
            let event_loop = get(rt, this, &LOOP)?;
            let found = protocol::method(rt, event_loop, &TIMER_HANDLE_CANCELLED)?;
            if found.is(BaseEventLoop::PY__TIMER_HANDLE_CANCELLED) {
                BaseEventLoop::timer_handle_cancelled(rt, event_loop, this)?;
            } else {
                found.call(rt, &[this], Value::NONE)?;
            }
        }
        let found = protocol::super_method(rt, Self::PY, Self::PY_CANCEL, this, &CANCEL)?;
        if found.is(Handle::PY_CANCEL) {
            return Handle::cancel_handle(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    #[native(doc = "Return a scheduled callback time.\n\nThe time is an absolute timestamp, using the same time\nreference as loop.time().\n")]
    fn when(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &WHEN)
    }
}

impl TimerHandle {
    /// `TimerHandle.__init__`.
    pub(super) fn init(rt: &mut Rt, this: Value, when: Value, callback: Value, args: Value, event_loop: Value, context: Value) -> PyResult<()> {
        let found = protocol::super_method(rt, Self::PY, Self::PY___INIT__, this, &INIT)?;
        if found.is(Handle::PY___INIT__) {
            Handle::init(rt, this, callback, args, event_loop, context)?;
        } else {
            found.call(rt, &[callback, args, event_loop, context], Value::NONE)?;
        }
        set(rt, this, &WHEN, when)?;
        set(rt, this, &SCHEDULED, Value::FALSE)
    }

    /// `TimerHandle._repr_info`.
    fn repr_info(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let found = protocol::super_method(rt, Self::PY, Self::PY__REPR_INFO, this, &REPR_INFO)?;
        let info = if found.is(Handle::PY__REPR_INFO) {
            Handle::repr_info(rt, this)?
        } else {
            found.call(rt, &[], Value::NONE)?
        };
        let cancelled = get(rt, this, &CANCELLED)?;
        let position = if truthy(rt, cancelled)? { 2 } else { 1 };
        let when = get(rt, this, &WHEN)?;
        let when = to_text(rt, when)?;
        let entry = text(rt, &format!("when={when}"))?;
        protocol::call_method(rt, info, &INSERT, &[small(position), entry], Value::NONE)?;
        Ok(info)
    }
}

// ── AbstractServer, AbstractEventLoop ────────────────────────────────────────────────────

/// `asyncio.events.AbstractServer`.
pub(crate) struct AbstractServer;

#[native(py, open, module = "asyncio.events", firstlineno = 204, doc = "Abstract server returned by create_server().")]
impl AbstractServer {
    #[native(signature = "(self)", doc = "Stop serving.  This leaves existing connections open.")]
    fn close(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Close all active connections.")]
    fn close_clients(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Close all active connections immediately.")]
    fn abort_clients(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Get the event loop the Server object is attached to.")]
    fn get_loop(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Return True if the server is accepting connections.")]
    fn is_serving(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(attr)]
    fn start_serving(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractServer", "start_serving")
    }

    #[native(attr)]
    fn serve_forever(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractServer", "serve_forever")
    }

    #[native(attr)]
    fn wait_closed(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractServer", "wait_closed")
    }

    #[native(attr)]
    fn __aenter__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractServer", "__aenter__")
    }

    #[native(attr)]
    fn __aexit__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractServer", "__aexit__")
    }
}

/// `asyncio.events.AbstractEventLoop`.
pub(crate) struct AbstractEventLoop;

#[native(py, open, module = "asyncio.events", firstlineno = 254, doc = "Abstract event loop.")]
impl AbstractEventLoop {
    #[native(signature = "(self)", doc = "Run the event loop until stop() is called.")]
    fn run_forever(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, future)", doc = "Run the event loop until a Future is done.\n\nReturn the Future's result, or raise its exception.\n")]
    fn run_until_complete(_this: This, rt: &mut Rt, _future: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Stop the event loop as soon as reasonable.\n\nExactly how soon that is may depend on the implementation, but\nno more I/O callbacks should be scheduled.\n")]
    fn stop(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Return whether the event loop is currently running.")]
    fn is_running(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Returns True if the event loop was closed.")]
    fn is_closed(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Close the loop.\n\nThe loop should not be running.\n\nThis is idempotent and irreversible.\n\nNo other methods should be called after this one.\n")]
    fn close(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(attr)]
    fn shutdown_asyncgens(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "shutdown_asyncgens")
    }

    #[native(attr)]
    fn shutdown_default_executor(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "shutdown_default_executor")
    }

    #[native(signature = "(self, handle)", doc = "Notification that a TimerHandle has been cancelled.")]
    fn _timer_handle_cancelled(_this: This, rt: &mut Rt, _handle: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, callback, *args, context=None)")]
    fn call_soon(this: This, rt: &mut Rt, callback: Value, context: Option<Value>, args: &[Value]) -> PyResult<Value> {
        let names = kwnames(rt, &[&CONTEXT_KEYWORD])?;
        let found = protocol::method(rt, this.value(), &CALL_LATER)?;
        let head = [small(0), callback];
        let tail = [context.unwrap_or(Value::NONE)];
        if found.receiver() == Value::NO_SELF {
            return call_spread(rt, found.callable(), &head, args, &tail, names);
        }
        call_spread(rt, found.callable(), &[found.receiver(), head[0], head[1]], args, &tail, names)
    }

    #[native(signature = "(self, delay, callback, *args, context=None)")]
    fn call_later(_this: This, rt: &mut Rt, _delay: Value, _callback: Value, _context: Option<Value>, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, when, callback, *args, context=None)")]
    fn call_at(_this: This, rt: &mut Rt, _when: Value, _callback: Value, _context: Option<Value>, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)")]
    fn time(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)")]
    fn create_future(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, coro, **kwargs)")]
    fn create_task(_this: This, rt: &mut Rt, _coro: Value, _kwargs: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, callback, *args, context=None)")]
    fn call_soon_threadsafe(_this: This, rt: &mut Rt, _callback: Value, _context: Option<Value>, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, executor, func, *args)")]
    fn run_in_executor(_this: This, rt: &mut Rt, _executor: Value, _func: Value, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, executor)")]
    fn set_default_executor(_this: This, rt: &mut Rt, _executor: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(attr)]
    fn getaddrinfo(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "getaddrinfo")
    }

    #[native(attr)]
    fn getnameinfo(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "getnameinfo")
    }

    #[native(attr)]
    fn create_connection(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "create_connection")
    }

    #[native(attr)]
    fn create_server(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "create_server")
    }

    #[native(attr)]
    fn sendfile(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sendfile")
    }

    #[native(attr)]
    fn start_tls(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "start_tls")
    }

    #[native(attr)]
    fn create_unix_connection(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "create_unix_connection")
    }

    #[native(attr)]
    fn create_unix_server(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "create_unix_server")
    }

    #[native(attr)]
    fn connect_accepted_socket(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "connect_accepted_socket")
    }

    #[native(attr)]
    fn create_datagram_endpoint(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "create_datagram_endpoint")
    }

    #[native(attr)]
    fn connect_read_pipe(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "connect_read_pipe")
    }

    #[native(attr)]
    fn connect_write_pipe(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "connect_write_pipe")
    }

    #[native(attr)]
    fn subprocess_shell(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "subprocess_shell")
    }

    #[native(attr)]
    fn subprocess_exec(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "subprocess_exec")
    }

    #[native(signature = "(self, fd, callback, *args)")]
    fn add_reader(_this: This, rt: &mut Rt, _fd: Value, _callback: Value, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, fd)")]
    fn remove_reader(_this: This, rt: &mut Rt, _fd: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, fd, callback, *args)")]
    fn add_writer(_this: This, rt: &mut Rt, _fd: Value, _callback: Value, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, fd)")]
    fn remove_writer(_this: This, rt: &mut Rt, _fd: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(attr)]
    fn sock_recv(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_recv")
    }

    #[native(attr)]
    fn sock_recv_into(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_recv_into")
    }

    #[native(attr)]
    fn sock_recvfrom(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_recvfrom")
    }

    #[native(attr)]
    fn sock_recvfrom_into(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_recvfrom_into")
    }

    #[native(attr)]
    fn sock_sendall(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_sendall")
    }

    #[native(attr)]
    fn sock_sendto(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_sendto")
    }

    #[native(attr)]
    fn sock_connect(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_connect")
    }

    #[native(attr)]
    fn sock_accept(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_accept")
    }

    #[native(attr)]
    fn sock_sendfile(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "AbstractEventLoop", "sock_sendfile")
    }

    #[native(signature = "(self, sig, callback, *args)")]
    fn add_signal_handler(_this: This, rt: &mut Rt, _sig: Value, _callback: Value, _args: &[Value]) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, sig)")]
    fn remove_signal_handler(_this: This, rt: &mut Rt, _sig: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, factory)")]
    fn set_task_factory(_this: This, rt: &mut Rt, _factory: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)")]
    fn get_task_factory(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)")]
    fn get_exception_handler(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, handler)")]
    fn set_exception_handler(_this: This, rt: &mut Rt, _handler: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, context)")]
    fn default_exception_handler(_this: This, rt: &mut Rt, _context: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, context)")]
    fn call_exception_handler(_this: This, rt: &mut Rt, _context: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)")]
    fn get_debug(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, enabled)")]
    fn set_debug(_this: This, rt: &mut Rt, _enabled: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

}

// ── policies ─────────────────────────────────────────────────────────────────────────────

/// `asyncio.events._AbstractEventLoopPolicy`.
pub(crate) struct AbstractEventLoopPolicy;

#[native(py, open, module = "asyncio.events", name = "_AbstractEventLoopPolicy", firstlineno = 668,
         doc = "Abstract policy for accessing the event loop.")]
impl AbstractEventLoopPolicy {
    #[native(signature = "(self)", doc = "Get the event loop for the current context.\n\nReturns an event loop object implementing the AbstractEventLoop interface,\nor raises an exception in case no event loop has been set for the\ncurrent context and the current policy does not specify to create one.\n\nIt should never return None.")]
    fn get_event_loop(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self, loop)", doc = "Set the event loop for the current context to loop.")]
    fn set_event_loop(_this: This, rt: &mut Rt, _event_loop: Value) -> PyResult<Value> {
        Err(not_implemented(rt))
    }

    #[native(signature = "(self)", doc = "Create and return a new event loop object according to this\npolicy's rules. If there's need to set this loop as the event loop for\nthe current context, set_event_loop must be called explicitly.")]
    fn new_event_loop(_this: This, rt: &mut Rt) -> PyResult<Value> {
        Err(not_implemented(rt))
    }
}

/// `asyncio.events._BaseDefaultEventLoopPolicy._Local`.
pub(crate) struct Local;

#[native(py, open, module = "asyncio.events", name = "_BaseDefaultEventLoopPolicy._Local", firstlineno = 706,
         bases = ["threading.local"])]
impl Local {
    #[native(attr)]
    fn _loop(_rt: &mut Rt) -> PyResult<Value> {
        Ok(Value::NONE)
    }
}

/// `asyncio.events._BaseDefaultEventLoopPolicy`.
pub(crate) struct BaseDefaultEventLoopPolicy;

#[native(py, open, module = "asyncio.events", name = "_BaseDefaultEventLoopPolicy", firstlineno = 691,
         bases = [AbstractEventLoopPolicy], fields = ["_local"],
         doc = "Default policy implementation for accessing the event loop.\n\nIn this policy, each thread has its own event loop.  However, we\nonly automatically create an event loop by default for the main\nthread; other threads by default have no event loop.\n\nOther policies may have different rules (e.g. a single global\nevent loop, or automatically creating an event loop per thread, or\nusing some other notion of context to which an event loop is\nassociated).\n")]
impl BaseDefaultEventLoopPolicy {
    #[native(attr)]
    fn _loop_factory(_rt: &mut Rt) -> PyResult<Value> {
        Ok(Value::NONE)
    }

    #[native(py = "_Local", attr)]
    fn local_class(rt: &mut Rt) -> PyResult<Value> {
        let class = support::vm_of(rt).state(&LOCAL_CLASS);
        if class.is_unbound() {
            return Err(rt.raise(Exc::SystemError, "_Local is not built"));
        }
        Ok(class)
    }

    fn __init__(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let local = protocol::call_method(rt, this, &LOCAL_CLASS_ATTR, &[], Value::NONE)?;
        set(rt, this, &LOCAL, local)
    }

    #[native(doc = "Get the event loop for the current context.\n\nReturns an instance of EventLoop or raises an exception.\n")]
    fn get_event_loop(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let local = get(rt, this, &LOCAL)?;
        let current = get(rt, local, &LOOP)?;
        if current.is_none() {
            let threading = THREADING.get_for(rt, this)?;
            let thread = protocol::call_method(rt, threading, &CURRENT_THREAD, &[], Value::NONE)?;
            let name = get(rt, thread, &NAME)?;
            let name = repr_text(rt, name)?;
            return Err(rt.raise(Exc::RuntimeError, format!("There is no current event loop in thread {name}.")));
        }
        let local = get(rt, this, &LOCAL)?;
        get(rt, local, &LOOP)
    }

    #[native(signature = "(self, loop)", doc = "Set the event loop.")]
    fn set_event_loop(this: This, rt: &mut Rt, event_loop: Value) -> PyResult<()> {
        let this = this.value();
        if !event_loop.is_none() {
            let abstract_loop = ABSTRACT_EVENT_LOOP.get_for(rt, this)?;
            if !isinstance(rt, event_loop, abstract_loop)? {
                let kind = rt.type_name(event_loop).to_string();
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("loop must be an instance of AbstractEventLoop or None, not '{kind}'"),
                ));
            }
        }
        let local = get(rt, this, &LOCAL)?;
        set(rt, local, &LOOP, event_loop)
    }

    #[native(doc = "Create a new event loop.\n\nYou must call set_event_loop() to make this the current event\nloop.\n")]
    fn new_event_loop(this: This, rt: &mut Rt) -> PyResult<Value> {
        protocol::call_method(rt, this.value(), &LOOP_FACTORY, &[], Value::NONE)
    }
}

/// `asyncio.events._RunningLoop`: the thread-local running loop of the pure-Python functions.
pub(crate) struct RunningLoop;

#[native(py, open, module = "asyncio.events", name = "_RunningLoop", firstlineno = 749, bases = ["threading.local"])]
impl RunningLoop {
    #[native(attr)]
    fn loop_pid(rt: &mut Rt) -> PyResult<Value> {
        tuple::from_slice(rt, &[Value::NONE, Value::NONE])
    }
}

// ── module functions ─────────────────────────────────────────────────────────────────────

/// A module function's binding with no parameters.
const fn no_params(qualname: &'static str) -> ModuleFn<0> {
    ModuleFn { signature: Signature { qualname, receiver: false, params: &[], positional_only: 0, positional: 0, defaults: 0, var_positional: false, var_keyword: false } }
}

/// A module function's binding with one positional-or-keyword parameter.
const fn one_param(qualname: &'static str, params: &'static [&'static str; 1]) -> ModuleFn<1> {
    ModuleFn { signature: Signature { qualname, receiver: false, params, positional_only: 0, positional: 1, defaults: 0, var_positional: false, var_keyword: false } }
}

static GET_RUNNING_LOOP_FN: ModuleFn<0> = no_params("get_running_loop");
static PRIVATE_GET_RUNNING_LOOP_FN: ModuleFn<0> = no_params("_get_running_loop");
static PRIVATE_SET_RUNNING_LOOP_FN: ModuleFn<1> = one_param("_set_running_loop", &["loop"]);
static INIT_POLICY_FN: ModuleFn<0> = no_params("_init_event_loop_policy");
static PRIVATE_GET_POLICY_FN: ModuleFn<0> = no_params("_get_event_loop_policy");
static PRIVATE_SET_POLICY_FN: ModuleFn<1> = one_param("_set_event_loop_policy", &["policy"]);
static GET_EVENT_LOOP_FN: ModuleFn<0> = no_params("get_event_loop");
static SET_EVENT_LOOP_FN: ModuleFn<1> = one_param("set_event_loop", &["loop"]);
static NEW_EVENT_LOOP_FN: ModuleFn<0> = no_params("new_event_loop");
static ON_FORK_FN: ModuleFn<0> = no_params("on_fork");

/// The module functions before `get_event_loop_policy`, in source order.
static EARLY_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("get_running_loop", NativeFn::Keywords(get_running_loop)).with_doc("get_running_loop()\n--\n\nReturn the running event loop.  Raise a RuntimeError if there is none.\n\nThis function is thread-specific.\n"),
    MethodDef::method("_get_running_loop", NativeFn::Keywords(private_get_running_loop)).with_doc("_get_running_loop()\n--\n\nReturn the running event loop or None.\n\nThis is a low-level function intended to be used by event loops.\nThis function is thread-specific.\n"),
    MethodDef::method("_set_running_loop", NativeFn::Keywords(private_set_running_loop)).with_doc("_set_running_loop(loop)\n--\n\nSet the running event loop.\n\nThis is a low-level function intended to be used by event loops.\nThis function is thread-specific.\n"),
    MethodDef::method("_init_event_loop_policy", NativeFn::Keywords(init_event_loop_policy)).with_doc("_init_event_loop_policy()\n--\n\n"),
    MethodDef::method("_get_event_loop_policy", NativeFn::Keywords(private_get_event_loop_policy)).with_doc("_get_event_loop_policy()\n--\n\nGet the current event loop policy."),
    MethodDef::method("_set_event_loop_policy", NativeFn::Keywords(private_set_event_loop_policy)).with_doc("_set_event_loop_policy(policy)\n--\n\nSet the current event loop policy.\n\nIf policy is None, the default policy is restored."),
    MethodDef::method("get_event_loop", NativeFn::Keywords(get_event_loop)).with_doc("get_event_loop()\n--\n\nReturn an asyncio event loop.\n\nWhen called from a coroutine or a callback (e.g. scheduled with call_soon\nor similar API), this function will always return the running event loop.\n\nIf there is no running event loop set, the function will return\nthe result of `get_event_loop_policy().get_event_loop()` call.\n"),
    MethodDef::method("set_event_loop", NativeFn::Keywords(set_event_loop)).with_doc("set_event_loop(loop)\n--\n\nEquivalent to calling get_event_loop_policy().set_event_loop(loop)."),
    MethodDef::method("new_event_loop", NativeFn::Keywords(new_event_loop)).with_doc("new_event_loop()\n--\n\nEquivalent to calling get_event_loop_policy().new_event_loop()."),
];

/// `on_fork`, registered with `os.register_at_fork`.
static ON_FORK: [MethodDef; 1] = [MethodDef::method("on_fork", NativeFn::Keywords(on_fork)).with_doc("on_fork()\n--\n\n")];

fn get_running_loop(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    GET_RUNNING_LOOP_FN.bind(rt, args, names)?;
    // NOTE: this function is implemented in C (see _asynciomodule.c)
    let function = GET_RUNNING_LOOP_GLOBAL.get_for(rt, module)?;
    let running = call(rt, function, &[])?;
    if running.is_none() {
        return Err(rt.raise(Exc::RuntimeError, "no running event loop"));
    }
    Ok(running)
}

fn private_get_running_loop(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    PRIVATE_GET_RUNNING_LOOP_FN.bind(rt, args, names)?;
    // NOTE: this function is implemented in C (see _asynciomodule.c)
    let local = RUNNING_LOOP.get_for(rt, module)?;
    let pair = get(rt, local, &LOOP_PID)?;
    let (running, pid) = unpack_pair(rt, pair)?;
    if !running.is_none() {
        let os = OS.get_for(rt, module)?;
        let current = protocol::call_method(rt, os, &GETPID, &[], Value::NONE)?;
        if compare::compare_bool(rt, pid, current, RichOp::Eq)? {
            return Ok(running);
        }
    }
    Ok(Value::NONE)
}

/// `a, b = pair`.
fn unpack_pair(rt: &mut Rt, pair: Value) -> PyResult<(Value, Value)> {
    let items = objects::typeops::sequence_tuple(rt, pair)?;
    let items = Gc::<tuple::Tuple>::exact(items).expect("a tuple");
    match tuple::len(items) {
        2 => Ok((tuple::item(items, 0), tuple::item(items, 1))),
        count if count > 2 => Err(rt.raise(Exc::ValueError, "too many values to unpack (expected 2)")),
        count => Err(rt.raise(Exc::ValueError, format!("not enough values to unpack (expected 2, got {count})"))),
    }
}

fn private_set_running_loop(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = PRIVATE_SET_RUNNING_LOOP_FN.bind(rt, args, names)?;
    let [event_loop] = bound.params;
    // NOTE: this function is implemented in C (see _asynciomodule.c)
    let os = OS.get_for(rt, module)?;
    let pid = protocol::call_method(rt, os, &GETPID, &[], Value::NONE)?;
    let pair = tuple::from_slice(rt, &[event_loop, pid])?;
    let local = RUNNING_LOOP.get_for(rt, module)?;
    set(rt, local, &LOOP_PID, pair)?;
    Ok(Value::NONE)
}

fn init_event_loop_policy(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    INIT_POLICY_FN.bind(rt, args, names)?;
    let lock = MODULE_LOCK.get_for(rt, module)?;
    with_block(rt, lock, |rt| {
        let policy = EVENT_LOOP_POLICY.get_for(rt, module)?;
        if policy.is_none() {
            // from .unix_events import _DefaultEventLoopPolicy
            let vm = support::vm_of(rt);
            let unix = import(vm, "asyncio.unix_events")?;
            let class = get(rt, unix, &DEFAULT_POLICY)?;
            let policy = call(rt, class, &[])?;
            set_global(rt, module, "_event_loop_policy", policy)?;
        }
        Ok(())
    })?;
    Ok(Value::NONE)
}

/// `global name; name = value` in the module `module`.
fn set_global(rt: &mut Rt, module: Value, name: &'static str, value: Value) -> PyResult<()> {
    let found = Gc::<vm::module::Module>::downcast(module).expect("a module function's receiver");
    let namespace = vm::module::namespace(found);
    let key = intern::intern_static(rt, name)?;
    dict::setitem(rt, namespace, key, value)
}

fn private_get_event_loop_policy(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    PRIVATE_GET_POLICY_FN.bind(rt, args, names)?;
    policy(rt, module)
}

/// `_get_event_loop_policy()`.
fn policy(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let policy = EVENT_LOOP_POLICY.get_for(rt, module)?;
    if policy.is_none() {
        let init = INIT_POLICY_GLOBAL.get_for(rt, module)?;
        call(rt, init, &[])?;
    }
    EVENT_LOOP_POLICY.get_for(rt, module)
}

/// `_get_event_loop_policy()` through the module's current global.
fn current_policy(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let function = GET_POLICY_GLOBAL.get_for(rt, module)?;
    call(rt, function, &[])
}

fn private_set_event_loop_policy(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = PRIVATE_SET_POLICY_FN.bind(rt, args, names)?;
    let [policy] = bound.params;
    if !policy.is_none() {
        let abstract_policy = ABSTRACT_POLICY.get_for(rt, module)?;
        if !isinstance(rt, policy, abstract_policy)? {
            let kind = rt.type_name(policy).to_string();
            return Err(rt.raise(
                Exc::TypeError,
                format!("policy must be an instance of AbstractEventLoopPolicy or None, not '{kind}'"),
            ));
        }
    }
    set_global(rt, module, "_event_loop_policy", policy)?;
    Ok(Value::NONE)
}

fn get_event_loop(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    GET_EVENT_LOOP_FN.bind(rt, args, names)?;
    // NOTE: this function is implemented in C (see _asynciomodule.c)
    let function = GET_RUNNING_LOOP_GLOBAL.get_for(rt, module)?;
    let current = call(rt, function, &[])?;
    if !current.is_none() {
        return Ok(current);
    }
    let policy = current_policy(rt, module)?;
    protocol::call_method(rt, policy, &GET_EVENT_LOOP, &[], Value::NONE)
}

fn set_event_loop(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = SET_EVENT_LOOP_FN.bind(rt, args, names)?;
    let [event_loop] = bound.params;
    let policy = current_policy(rt, module)?;
    protocol::call_method(rt, policy, &SET_EVENT_LOOP, &[event_loop], Value::NONE)?;
    Ok(Value::NONE)
}

fn new_event_loop(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    NEW_EVENT_LOOP_FN.bind(rt, args, names)?;
    let policy = current_policy(rt, module)?;
    protocol::call_method(rt, policy, &NEW_EVENT_LOOP, &[], Value::NONE)
}

fn on_fork(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    ON_FORK_FN.bind(rt, args, names)?;
    // Reset the loop and wakeupfd in the forked child process.
    let policy = EVENT_LOOP_POLICY.get_for(rt, module)?;
    if !policy.is_none() {
        let base = BASE_DEFAULT_POLICY.get_for(rt, module)?;
        let local = protocol::call_method(rt, base, &LOCAL_CLASS_ATTR, &[], Value::NONE)?;
        let policy = EVENT_LOOP_POLICY.get_for(rt, module)?;
        set(rt, policy, &LOCAL, local)?;
    }
    let setter = SET_RUNNING_LOOP_GLOBAL.get_for(rt, module)?;
    call(rt, setter, &[Value::NONE])?;
    let signal = SIGNAL.get_for(rt, module)?;
    protocol::call_method(rt, signal, &SET_WAKEUP_FD, &[small(-1)], Value::NONE)?;
    Ok(Value::NONE)
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.events` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, ALL)?;
    bind_name(vm, target, "__all__", all)?;
    for (name, module) in [
        ("contextvars", "contextvars"),
        ("os", "os"),
        ("signal", "signal"),
        ("socket", "socket"),
        ("subprocess", "subprocess"),
        ("sys", "sys"),
        ("threading", "threading"),
        ("warnings", "warnings"),
    ] {
        let imported = import(vm, module)?;
        bind_name(vm, target, name, imported)?;
    }
    import_sibling(vm, target, "format_helpers", "asyncio.format_helpers")?;

    members::instantiate(vm, target, &members::ASYNCIO__EVENTS)?;
    take_holders(vm, target, &HOLDERS, &["AbstractServer", "AbstractEventLoop"])?;

    for (name, class) in [
        ("Handle", Handle::PY),
        ("_ThreadSafeHandle", ThreadSafeHandle::PY),
        ("TimerHandle", TimerHandle::PY),
        ("AbstractServer", AbstractServer::PY),
        ("AbstractEventLoop", AbstractEventLoop::PY),
        ("_AbstractEventLoopPolicy", AbstractEventLoopPolicy::PY),
    ] {
        let made = class.create(vm, target)?;
        bind_name(vm, target, name, made)?;
    }
    let local = Local::PY.create(vm, target)?;
    vm.set_state(&LOCAL_CLASS, local);
    let policy = BaseDefaultEventLoopPolicy::PY.create(vm, target)?;
    vm.set_state(&LOCAL_CLASS, Value::UNBOUND);
    vm.set_state(&HOLDERS, Value::UNBOUND);
    bind_name(vm, target, "_BaseDefaultEventLoopPolicy", policy)?;

    // Event loop policy.  The policy itself is always global, even if the
    // policy's rules say that there is an event loop per thread (or other
    // notion of context).  The default policy is installed by the first
    // call to get_event_loop_policy().
    bind_name(vm, target, "_event_loop_policy", Value::NONE)?;
    // Lock for protecting the on-the-fly creation of the event loop policy.
    let threading = lookup(vm, target, "threading")?;
    let lock_class = read(&mut vm.rt, threading, "Lock")?;
    let lock = call(&mut vm.rt, lock_class, &[])?;
    bind_name(vm, target, "_lock", lock)?;
    // A TLS for the running event loop, used by _get_running_loop.
    let running = RunningLoop::PY.create(vm, target)?;
    bind_name(vm, target, "_RunningLoop", running)?;
    let instance = call(&mut vm.rt, running, &[])?;
    bind_name(vm, target, "_running_loop", instance)?;

    bind_natives(vm, target, EARLY_FUNCTIONS)?;

    // Alias pure-Python implementations for testing purposes.
    for (alias, name) in [
        ("_py__get_running_loop", "_get_running_loop"),
        ("_py__set_running_loop", "_set_running_loop"),
        ("_py_get_running_loop", "get_running_loop"),
        ("_py_get_event_loop", "get_event_loop"),
    ] {
        let value = lookup(vm, target, name)?;
        bind_name(vm, target, alias, value)?;
    }

    // try:
    //     from _asyncio import (_get_running_loop, _set_running_loop,
    //                           get_running_loop, get_event_loop)
    // `natives` runs the source while `_asyncio` is blocked.
    let accelerator = import(vm, "_asyncio")?;
    let mut found = [Value::NONE; 4];
    for (slot, name) in found.iter_mut().zip(["_get_running_loop", "_set_running_loop", "get_running_loop", "get_event_loop"]) {
        *slot = read(&mut vm.rt, accelerator, name)?;
    }
    for (value, (name, alias)) in found.into_iter().zip([
        ("_get_running_loop", "_c__get_running_loop"),
        ("_set_running_loop", "_c__set_running_loop"),
        ("get_running_loop", "_c_get_running_loop"),
        ("get_event_loop", "_c_get_event_loop"),
    ]) {
        bind_name(vm, target, name, value)?;
        bind_name(vm, target, alias, value)?;
    }

    let os = lookup(vm, target, "os")?;
    let fork = intern::intern_static(&mut vm.rt, "fork")?;
    if objects::attribute::getattr_opt(&mut vm.rt, os, fork)?.is_some() {
        bind_natives(vm, target, &ON_FORK)?;
        let on_fork = lookup(vm, target, "on_fork")?;
        let register = read(&mut vm.rt, os, "register_at_fork")?;
        let names = kwnames(&mut vm.rt, &[&AFTER_IN_CHILD])?;
        calls::call(&mut vm.rt, register, &[on_fork], names)?;
    }
    Ok(())
}

names! {
    AFTER_IN_CHILD = "after_in_child";
}
