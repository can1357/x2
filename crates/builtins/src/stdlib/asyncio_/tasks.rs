//! `asyncio.tasks`: the port of the pinned library's `asyncio/tasks.py` (ADR 0217, roadmap
//! 3.19).
//!
//! `create_task`, `_release_waiter`, `ensure_future`, `_discard_awaited_by` and `gather` (with
//! a native `_GatherCallback` callable over exact GC-traced instance fields) are Rust natives;
//! fast paths call `_asyncio` directly on exact native `Future`/`Task` instances while
//! preserving every module-global and subclass override through the protocol. `_PyTask`,
//! `wait`, `wait_for`, `_wait`, `_cancel_and_wait`, `_AsCompletedIterator`, `as_completed`,
//! `__sleep0`, `sleep`, `_GatheringFuture`, `shield`, `run_coroutine_threadsafe`,
//! `create_eager_task_factory` and the `_py_*` registry functions stay precompiled in
//! `tasks/members.py`.

use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Exc, MethodDef, NativeFn, TypeFlags, call as calls, instance, intern, set, typeops};
use vm::binding::protocol;
use vm::binding::{Gc, PyResult, Rt, Signature, Value};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, TypeKey, VmThread};

use super::base_events::BaseEventLoop;
use super::base_futures;
use super::coroutines;
use super::futures;
use super::support::{
    self, ModuleFn, bind_name, bind_natives, call, call_method, chain, get, globals, handling,
    import, import_sibling, kwnames, lookup, names, passed, read, set as set_attr, small,
    str_tuple, truthy, vm_of,
};
use super::taskgroups::call_with_kwargs;
use crate::stdlib::asyncio;
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.tasks",
    doc: Some("Support for tasks, coroutines and the scheduler."),
    imports: &[],
    natives: &["_asyncio"],
    exec,
};

/// The precompiled `_wrap_awaitable` coroutine function used by `ensure_future` for
/// non-coroutine awaitables (removed from the module namespace after instantiation).
static WRAP_AWAITABLE: StateKey = StateKey::new("asyncio.tasks._wrap_awaitable");

/// Registry identity of the internal native callable registered as `gather`'s done callback.
static GATHER_CALLBACK_TYPE: TypeKey = TypeKey::new("asyncio.tasks._GatherCallback");

// Instance fields of `_GatherCallback`.
const CB_MODULE: usize = 0;
const CB_OUTER: usize = 1;
const CB_CHILDREN: usize = 2;
const CB_CUR_TASK: usize = 3;
const CB_RETURN_EXC: usize = 4;
const CB_NFUTS: usize = 5;
const CB_NFINISHED: usize = 6;
const CB_FIELDS: u16 = 7;

const ALL: &[&str] = &[
    "Task",
    "create_task",
    "FIRST_COMPLETED",
    "FIRST_EXCEPTION",
    "ALL_COMPLETED",
    "wait",
    "wait_for",
    "as_completed",
    "sleep",
    "gather",
    "shield",
    "ensure_future",
    "run_coroutine_threadsafe",
    "current_task",
    "all_tasks",
    "create_eager_task_factory",
    "eager_task_factory",
    "_register_task",
    "_unregister_task",
    "_enter_task",
    "_leave_task",
];

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "concurrent",
    "contextvars",
    "functools",
    "inspect",
    "itertools",
    "math",
    "types",
    "weakref",
    "GenericAlias",
    "base_tasks",
    "coroutines",
    "events",
    "exceptions",
    "futures",
    "queues",
    "timeouts",
    "_task_name_counter",
    "current_task",
    "all_tasks",
    "Task",
    "_PyTask",
    "_asyncio",
    "_CTask",
    "create_task",
    "FIRST_COMPLETED",
    "FIRST_EXCEPTION",
    "ALL_COMPLETED",
    "wait",
    "_release_waiter",
    "wait_for",
    "_wait",
    "_cancel_and_wait",
    "_AsCompletedIterator",
    "as_completed",
    "__sleep0",
    "sleep",
    "ensure_future",
    "_GatheringFuture",
    "_discard_awaited_by",
    "gather",
    "shield",
    "run_coroutine_threadsafe",
    "create_eager_task_factory",
    "eager_task_factory",
    "_scheduled_tasks",
    "_eager_tasks",
    "_current_tasks",
    "_register_task",
    "_register_eager_task",
    "_enter_task",
    "_leave_task",
    "_swap_current_task",
    "_unregister_task",
    "_unregister_eager_task",
    "_py_current_task",
    "_py_register_task",
    "_py_register_eager_task",
    "_py_unregister_task",
    "_py_unregister_eager_task",
    "_py_enter_task",
    "_py_leave_task",
    "_py_swap_current_task",
    "_py_all_tasks",
    "_c_current_task",
    "_c_register_task",
    "_c_register_eager_task",
    "_c_unregister_task",
    "_c_unregister_eager_task",
    "_c_enter_task",
    "_c_leave_task",
    "_c_swap_current_task",
    "_c_all_tasks",
];

names! {
    GET_RUNNING_LOOP = "get_running_loop";
    GET_RUNNING_LOOP_PRIVATE = "_get_running_loop";
    GET_EVENT_LOOP = "get_event_loop";
    CREATE_TASK = "create_task";
    CREATE_FUTURE = "create_future";
    DONE = "done";
    CANCELLED = "cancelled";
    SET_RESULT = "set_result";
    SET_EXCEPTION = "set_exception";
    EXCEPTION = "exception";
    RESULT = "result";
    ADD_DONE_CALLBACK = "add_done_callback";
    MAKE_CANCELLED_ERROR = "_make_cancelled_error";
    CANCEL_MESSAGE = "_cancel_message";
    CANCEL_REQUESTED = "_cancel_requested";
    LOG_DESTROY_PENDING = "_log_destroy_pending";
    CLOSE = "close";
    ISFUTURE = "isfuture";
    GET_LOOP = "_get_loop";
    ISCOROUTINE = "iscoroutine";
    ISAWAITABLE = "isawaitable";
    ADD_TO_AWAITED_BY = "future_add_to_awaited_by";
    DISCARD_FROM_AWAITED_BY = "future_discard_from_awaited_by";
    CANCELLED_ERROR = "CancelledError";
    LOOP_KW = "loop";
}

globals! { "asyncio.tasks":
    EVENTS = "events";
    EXCEPTIONS = "exceptions";
    FUTURES = "futures";
    COROUTINES = "coroutines";
    INSPECT = "inspect";
    CURRENT_TASK = "current_task";
    ENSURE_FUTURE = "ensure_future";
    GATHERING_FUTURE = "_GatheringFuture";
    DISCARD_AWAITED_BY = "_discard_awaited_by";
}

static CREATE_TASK_FN: ModuleFn<1> = ModuleFn {
    signature: Signature {
        qualname: "create_task",
        receiver: false,
        params: &["coro"],
        positional_only: 0,
        positional: 1,
        defaults: 0,
        var_positional: false,
        var_keyword: true,
    },
};

static RELEASE_WAITER_FN: ModuleFn<1> = ModuleFn {
    signature: Signature {
        qualname: "_release_waiter",
        receiver: false,
        params: &["waiter"],
        positional_only: 0,
        positional: 1,
        defaults: 0,
        var_positional: true,
        var_keyword: false,
    },
};

static ENSURE_FUTURE_FN: ModuleFn<2> = ModuleFn {
    signature: Signature {
        qualname: "ensure_future",
        receiver: false,
        params: &["coro_or_future", "loop"],
        positional_only: 0,
        positional: 1,
        defaults: 1 << 1,
        var_positional: false,
        var_keyword: false,
    },
};

static DISCARD_AWAITED_BY_FN: ModuleFn<2> = ModuleFn {
    signature: Signature {
        qualname: "_discard_awaited_by",
        receiver: false,
        params: &["children", "waiter"],
        positional_only: 0,
        positional: 2,
        defaults: 0,
        var_positional: false,
        var_keyword: false,
    },
};

static GATHER_FN: ModuleFn<1> = ModuleFn {
    signature: Signature {
        qualname: "gather",
        receiver: false,
        params: &["return_exceptions"],
        positional_only: 0,
        positional: 0,
        defaults: 1 << 0,
        var_positional: true,
        var_keyword: false,
    },
};

const DOC_CREATE_TASK: &str = "create_task(coro, **kwargs)\n--\n\nSchedule the execution of a coroutine object in a spawn task.\n\nReturn a Task object.\n";
const DOC_ENSURE_FUTURE: &str = "ensure_future(coro_or_future, *, loop=None)\n--\n\nWrap a coroutine or an awaitable in a future.\n\nIf the argument is a Future, it is returned directly.\n";
const DOC_GATHER: &str = "gather(*coros_or_futures, return_exceptions=False)\n--\n\nReturn a future aggregating results from the given coroutines/futures.\n\nCoroutines will be wrapped in a future and scheduled in the event\nloop. They will not necessarily be scheduled in the same order as\npassed in.\n\nAll futures must share the same event loop.  If all the tasks are\ndone successfully, the returned future's result is the list of\nresults (in the order of the original sequence, not necessarily\nthe order of results arrival).  If *return_exceptions* is True,\nexceptions in the tasks are treated the same as successful\nresults, and gathered in the result list; otherwise, the first\nraised exception will be immediately propagated to the returned\nfuture.\n\nCancellation: if the outer Future is cancelled, all children (that\nhave not completed yet) are also cancelled.  If any child is\ncancelled, this is treated as if it raised CancelledError --\nthe outer Future is *not* cancelled in this case.  (This is to\nprevent the cancellation of one child to cause other children to\nbe cancelled.)\n\nIf *return_exceptions* is False, cancelling gather() after it\nhas been marked done won't cancel any submitted awaitables.\nFor instance, gather can be marked done after propagating an\nexception to the caller, therefore, calling ``gather.cancel()``\nafter catching an exception (raised by one of the awaitables) from\ngather won't cancel any other awaitables.\n";

static FUNCTIONS: [MethodDef; 5] = [
    MethodDef::method("create_task", NativeFn::Keywords(create_task_entry))
        .with_doc(DOC_CREATE_TASK),
    MethodDef::method("_release_waiter", NativeFn::Keywords(release_waiter_entry))
        .with_doc("_release_waiter(waiter, *args)\n--\n\n"),
    MethodDef::method("ensure_future", NativeFn::Keywords(ensure_future_entry))
        .with_doc(DOC_ENSURE_FUTURE),
    MethodDef::method("_discard_awaited_by", NativeFn::Keywords(discard_awaited_by_entry))
        .with_doc("_discard_awaited_by(children, waiter)\n--\n\n"),
    MethodDef::method("gather", NativeFn::Keywords(gather_entry)).with_doc(DOC_GATHER),
];

fn is_own_fn(value: Value, index: usize) -> bool {
    Gc::<objects::descr::NativeFunction>::downcast(value)
        .is_some_and(|func| core::ptr::eq(func.def(), &FUNCTIONS[index]))
}

// ── protocol-respecting fast helpers ─────────────────────────────────────────────────────

fn call_events_get_running_loop(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let events = EVENTS.get_for(rt, module)?;
    let func = get(rt, events, &GET_RUNNING_LOOP)?;
    if asyncio::is_get_running_loop_fn(func) {
        return asyncio::native_require_running_loop(rt);
    }
    call(rt, func, &[])
}

fn call_events_get_running_loop_private(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let events = EVENTS.get_for(rt, module)?;
    let func = get(rt, events, &GET_RUNNING_LOOP_PRIVATE)?;
    if asyncio::is_get_running_loop_private_fn(func) {
        return Ok(asyncio::native_get_running_loop(rt));
    }
    call(rt, func, &[])
}

fn call_events_get_event_loop(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let events = EVENTS.get_for(rt, module)?;
    let func = get(rt, events, &GET_EVENT_LOOP)?;
    if asyncio::is_get_event_loop_fn(func) {
        return asyncio::native_get_event_loop(rt);
    }
    call(rt, func, &[])
}

fn call_isfuture(rt: &mut Rt, module: Value, obj: Value) -> PyResult<bool> {
    let futures_mod = FUTURES.get_for(rt, module)?;
    let func = get(rt, futures_mod, &ISFUTURE)?;
    if base_futures::is_isfuture_fn(func) {
        return base_futures::is_future(rt, obj);
    }
    let result = call(rt, func, &[obj])?;
    truthy(rt, result)
}

fn call_future_get_loop(rt: &mut Rt, module: Value, fut: Value) -> PyResult<Value> {
    let futures_mod = FUTURES.get_for(rt, module)?;
    let func = get(rt, futures_mod, &GET_LOOP)?;
    if futures::is_get_loop_fn(func) {
        return futures::future_get_loop(rt, fut);
    }
    call(rt, func, &[fut])
}

fn call_iscoroutine(rt: &mut Rt, module: Value, obj: Value) -> PyResult<bool> {
    let coros_mod = COROUTINES.get_for(rt, module)?;
    let func = get(rt, coros_mod, &ISCOROUTINE)?;
    if coroutines::is_iscoroutine_fn(func) {
        return coroutines::check_iscoroutine(rt, coros_mod, obj);
    }
    let result = call(rt, func, &[obj])?;
    truthy(rt, result)
}

fn call_awaited_by_add(rt: &mut Rt, module: Value, fut: Value, waiter: Value) -> PyResult<()> {
    let futures_mod = FUTURES.get_for(rt, module)?;
    let func = get(rt, futures_mod, &ADD_TO_AWAITED_BY)?;
    if asyncio::is_future_add_to_awaited_by_fn(func) {
        return asyncio::native_awaited_by_add(rt, fut, waiter);
    }
    call(rt, func, &[fut, waiter]).map(drop)
}

fn call_awaited_by_discard(rt: &mut Rt, module: Value, fut: Value, waiter: Value) -> PyResult<()> {
    let futures_mod = FUTURES.get_for(rt, module)?;
    let func = get(rt, futures_mod, &DISCARD_FROM_AWAITED_BY)?;
    if asyncio::is_future_discard_from_awaited_by_fn(func) {
        return asyncio::native_awaited_by_discard(rt, fut, waiter);
    }
    call(rt, func, &[fut, waiter]).map(drop)
}

fn fut_done(rt: &mut Rt, fut: Value) -> PyResult<bool> {
    if asyncio::is_native_future_exact(rt, fut) {
        return Ok(asyncio::native_future_done(rt, fut));
    }
    let done = call_method(rt, fut, &DONE, &[])?;
    truthy(rt, done)
}

fn fut_cancelled(rt: &mut Rt, fut: Value) -> PyResult<bool> {
    if asyncio::is_native_future_exact(rt, fut) {
        return Ok(asyncio::native_future_cancelled(rt, fut));
    }
    let cancelled = call_method(rt, fut, &CANCELLED, &[])?;
    truthy(rt, cancelled)
}

fn fut_exception(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if asyncio::is_native_future_exact(rt, fut) {
        return asyncio::native_future_exception(rt, fut);
    }
    call_method(rt, fut, &EXCEPTION, &[])
}

fn fut_result(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if asyncio::is_native_future_exact(rt, fut) {
        return asyncio::native_future_result(rt, fut);
    }
    call_method(rt, fut, &RESULT, &[])
}

fn fut_make_cancelled_error(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if asyncio::is_native_future_exact(rt, fut) {
        return asyncio::native_future_make_cancelled_error(rt, fut);
    }
    call_method(rt, fut, &MAKE_CANCELLED_ERROR, &[])
}

// ── create_task, _release_waiter, ensure_future, _discard_awaited_by ────────────────────

fn create_task_entry(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = CREATE_TASK_FN.bind(rt, args, names)?;
    let [coro] = bound.params;
    let kwargs = bound.keywords;
    let event_loop = call_events_get_running_loop(rt, module)?;
    let found = protocol::method(rt, event_loop, &CREATE_TASK)?;
    if found.is(BaseEventLoop::PY_CREATE_TASK) {
        return BaseEventLoop::new_task(rt, event_loop, coro, kwargs);
    }
    if Gc::<Dict>::downcast(kwargs).is_none_or(|d| dict::len(d) == 0) {
        return found.call(rt, &[coro], Value::NONE);
    }
    let create = get(rt, event_loop, &CREATE_TASK)?;
    call_with_kwargs(rt, create, coro, kwargs)
}

fn release_waiter_entry(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = RELEASE_WAITER_FN.bind(rt, args, names)?;
    let [waiter] = bound.params;
    if !fut_done(rt, waiter)? {
        if asyncio::is_native_future_exact(rt, waiter) && !asyncio::is_native_task_exact(rt, waiter) {
            asyncio::native_future_set_result(rt, waiter, Value::NONE)?;
        } else {
            call_method(rt, waiter, &SET_RESULT, &[Value::NONE])?;
        }
    }
    Ok(Value::NONE)
}

fn ensure_future_impl(
    rt: &mut Rt,
    module: Value,
    coro_or_future: Value,
    event_loop: Value,
) -> PyResult<Value> {
    if call_isfuture(rt, module, coro_or_future)? {
        if !event_loop.is_none() {
            let fut_loop = call_future_get_loop(rt, module, coro_or_future)?;
            if event_loop != fut_loop {
                return Err(rt.raise(
                    Exc::ValueError,
                    "The future belongs to a different loop than the one specified as the loop argument",
                ));
            }
        }
        return Ok(coro_or_future);
    }
    let mut coro = coro_or_future;
    let mut should_close = true;
    if !call_iscoroutine(rt, module, coro)? {
        let inspect = INSPECT.get_for(rt, module)?;
        let awaitable = call_method(rt, inspect, &ISAWAITABLE, &[coro])?;
        if truthy(rt, awaitable)? {
            let wrapper = vm_of(rt).state(&WRAP_AWAITABLE);
            coro = call(rt, wrapper, &[coro])?;
            should_close = false;
        } else {
            return Err(rt.raise(
                Exc::TypeError,
                "An asyncio.Future, a coroutine or an awaitable is required",
            ));
        }
    }
    let event_loop = if event_loop.is_none() {
        call_events_get_event_loop(rt, module)?
    } else {
        event_loop
    };
    let found = protocol::method(rt, event_loop, &CREATE_TASK)?;
    let created = if found.is(BaseEventLoop::PY_CREATE_TASK) {
        BaseEventLoop::new_task(rt, event_loop, coro, Value::NONE)
    } else {
        found.call(rt, &[coro], Value::NONE)
    };
    match created {
        Ok(task) => Ok(task),
        Err(_) if should_close && rt.pending_matches(Exc::RuntimeError) => {
            let pending = rt.take_exception();
            abi::rooted(rt, 2, |rt, held| {
                held.set(0, pending);
                held.set(1, coro);
                let closed = handling(rt, pending, |rt| call_method(rt, held[1], &CLOSE, &[]));
                match closed {
                    Ok(_) => Err(rt.raise_value(held[0])),
                    Err(_) => Err(chain(rt, held[0])),
                }
            })
        }
        Err(raised) => Err(raised),
    }
}

fn ensure_future_entry(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = ENSURE_FUTURE_FN.bind(rt, args, names)?;
    let [coro_or_future, event_loop] = bound.params;
    let event_loop = passed(event_loop).unwrap_or(Value::NONE);
    ensure_future_impl(rt, module, coro_or_future, event_loop)
}

fn discard_awaited_by_impl(rt: &mut Rt, module: Value, children: Value, waiter: Value) -> PyResult<()> {
    let futures_mod = FUTURES.get_for(rt, module)?;
    let func = get(rt, futures_mod, &DISCARD_FROM_AWAITED_BY)?;
    let fast = asyncio::is_future_discard_from_awaited_by_fn(func);
    if let Some(items) = Gc::<List>::exact(children) {
        if fast && !asyncio::is_native_future(rt, waiter) {
            return Ok(());
        }
        for index in 0..list::len(items) {
            let Some(fut) = list::item_at(items, index) else {
                break;
            };
            if fast {
                asyncio::native_awaited_by_discard(rt, fut, waiter)?;
            } else {
                call(rt, func, &[fut, waiter])?;
            }
        }
        return Ok(());
    }
    let iterator = objects::container::iter(rt, children)?;
    while let Some(fut) = objects::container::next(rt, iterator)? {
        if fast {
            asyncio::native_awaited_by_discard(rt, fut, waiter)?;
        } else {
            call(rt, func, &[fut, waiter])?;
        }
    }
    Ok(())
}

fn discard_awaited_by_entry(
    rt: &mut Rt,
    module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let bound = DISCARD_AWAITED_BY_FN.bind(rt, args, names)?;
    let [children, waiter] = bound.params;
    discard_awaited_by_impl(rt, module, children, waiter)?;
    Ok(Value::NONE)
}

fn discard_awaited_by_through(
    rt: &mut Rt,
    module: Value,
    children: Value,
    waiter: Value,
) -> PyResult<()> {
    let func = DISCARD_AWAITED_BY.get_for(rt, module)?;
    if is_own_fn(func, 3) {
        return discard_awaited_by_impl(rt, module, children, waiter);
    }
    call(rt, func, &[children, waiter]).map(drop)
}

// ── _GatherCallback and gather ───────────────────────────────────────────────────────────

static GATHER_CB_METHODS: &[MethodDef] = &[MethodDef::method("__call__", NativeFn::OneArg(gather_cb_call))];

fn ensure_gather_cb_type(vm: &mut VmThread) -> PyResult<Gc<objects::Type>> {
    if let Some(ty) = vm.registered_type(&GATHER_CALLBACK_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_GatherCallback",
            module: "asyncio.tasks",
            doc: None,
            layout: instance::layout(CB_FIELDS),
            flags: TypeFlags::NONE,
            methods: GATHER_CB_METHODS,
        },
        &[],
    )?;
    vm.register_type(&GATHER_CALLBACK_TYPE, ty);
    Ok(ty)
}

#[inline(always)]
fn cb_get(rt: &Rt, cb: Value, index: usize) -> Value {
    rt.fields(cb).expect("gather callback").get(index)
}

#[inline(always)]
fn cb_set(rt: &Rt, cb: Value, index: usize, value: Value) {
    instance::set_field(rt, cb, u32::try_from(index).expect("small index"), value);
}

fn gather_cb_call(rt: &mut Rt, cb: Value, fut: Value) -> PyResult<Value> {
    let nfinished = cb_get(rt, cb, CB_NFINISHED).as_int() + 1;
    cb_set(rt, cb, CB_NFINISHED, small(nfinished));

    let module = cb_get(rt, cb, CB_MODULE);
    let cur_task = cb_get(rt, cb, CB_CUR_TASK);
    if !cur_task.is_none() {
        call_awaited_by_discard(rt, module, fut, cur_task)?;
    }

    let outer = cb_get(rt, cb, CB_OUTER);
    if outer.is_none() || fut_done(rt, outer)? {
        if !fut_cancelled(rt, fut)? {
            // Mark exception retrieved.
            fut_exception(rt, fut)?;
        }
        return Ok(Value::NONE);
    }

    let return_exceptions = cb_get(rt, cb, CB_RETURN_EXC) == Value::TRUE;
    if !return_exceptions {
        if fut_cancelled(rt, fut)? {
            let exc = fut_make_cancelled_error(rt, fut)?;
            let children = cb_get(rt, cb, CB_CHILDREN);
            discard_awaited_by_through(rt, module, children, cur_task)?;
            call_method(rt, outer, &SET_EXCEPTION, &[exc])?;
            return Ok(Value::NONE);
        }
        let exc = fut_exception(rt, fut)?;
        if !exc.is_none() {
            let children = cb_get(rt, cb, CB_CHILDREN);
            discard_awaited_by_through(rt, module, children, cur_task)?;
            call_method(rt, outer, &SET_EXCEPTION, &[exc])?;
            return Ok(Value::NONE);
        }
    }

    let nfuts = cb_get(rt, cb, CB_NFUTS).as_int();
    if nfinished == nfuts {
        let children = cb_get(rt, cb, CB_CHILDREN);
        let children_list = Gc::<List>::exact(children).expect("gather children list");
        let count = list::len(children_list);
        let results = list::from_slice(rt, &[])?;
        let results_list = Gc::<List>::exact(results).expect("a new list");
        let mut last_fut = fut;
        for index in 0..count {
            let Some(child) = list::item_at(children_list, index) else {
                break;
            };
            last_fut = child;
            let res = if fut_cancelled(rt, child)? {
                let msg = if asyncio::is_native_future_exact(rt, child) {
                    asyncio::native_future_cancel_message(rt, child)
                } else {
                    get(rt, child, &CANCEL_MESSAGE)?
                };
                let arg = if msg.is_none() {
                    objects::string::from_str(rt, "")?
                } else {
                    msg
                };
                let exceptions = EXCEPTIONS.get_for(rt, module)?;
                let exc_class = get(rt, exceptions, &CANCELLED_ERROR)?;
                call(rt, exc_class, &[arg])?
            } else {
                let exc = fut_exception(rt, child)?;
                if exc.is_none() {
                    fut_result(rt, child)?
                } else {
                    exc
                }
            };
            list::append(rt, results_list, res)?;
        }
        let cancel_requested = get(rt, outer, &CANCEL_REQUESTED)?;
        if truthy(rt, cancel_requested)? {
            let exc = fut_make_cancelled_error(rt, last_fut)?;
            call_method(rt, outer, &SET_EXCEPTION, &[exc])?;
        } else {
            call_method(rt, outer, &SET_RESULT, &[results])?;
        }
    }
    Ok(Value::NONE)
}

fn gather_entry(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = GATHER_FN.bind(rt, args, names)?;
    let [return_exceptions] = bound.params;
    let return_exceptions = match passed(return_exceptions) {
        Some(value) => truthy(rt, value)?,
        None => false,
    };
    let coros_or_futures = bound.rest;

    if coros_or_futures.is_empty() {
        let event_loop = call_events_get_event_loop(rt, module)?;
        let outer = call_method(rt, event_loop, &CREATE_FUTURE, &[])?;
        let empty = list::from_slice(rt, &[])?;
        call_method(rt, outer, &SET_RESULT, &[empty])?;
        return Ok(outer);
    }

    let mut event_loop = call_events_get_running_loop_private(rt, module)?;
    let cur_task = if !event_loop.is_none() {
        let current_fn = CURRENT_TASK.get_for(rt, module)?;
        if asyncio::is_current_task_fn(current_fn) {
            asyncio::native_current_task(rt, event_loop)
        } else {
            call(rt, current_fn, &[event_loop])?
        }
    } else {
        Value::NONE
    };

    let arg_to_fut = dict::new(rt)?;
    let arg_to_fut_dict = Gc::<Dict>::exact(arg_to_fut).expect("a new dict");
    let children = list::from_slice(rt, &[])?;
    let children_list = Gc::<List>::exact(children).expect("a new list");
    let done_futs = list::from_slice(rt, &[])?;
    let done_futs_list = Gc::<List>::exact(done_futs).expect("a new list");

    let cb_ty = ensure_gather_cb_type(vm_of(rt))?;
    let cb = instance::new(rt, cb_ty)?;
    cb_set(rt, cb, CB_MODULE, module);
    cb_set(rt, cb, CB_OUTER, Value::NONE);
    cb_set(rt, cb, CB_CHILDREN, children);
    cb_set(rt, cb, CB_CUR_TASK, cur_task);
    cb_set(rt, cb, CB_RETURN_EXC, Value::from_bool(return_exceptions));
    cb_set(rt, cb, CB_NFUTS, small(0));
    cb_set(rt, cb, CB_NFINISHED, small(0));

    let mut nfuts: i64 = 0;
    for &arg in coros_or_futures {
        let fut = if let Some(existing) = dict::lookup(rt, arg_to_fut_dict, arg)? {
            existing
        } else {
            let ef = ENSURE_FUTURE.get_for(rt, module)?;
            let fut = if is_own_fn(ef, 2) {
                ensure_future_impl(rt, module, arg, event_loop)?
            } else {
                let kws = kwnames(rt, &[&LOOP_KW])?;
                calls::call(rt, ef, &[arg, event_loop], kws)?
            };
            if event_loop.is_none() {
                event_loop = call_future_get_loop(rt, module, fut)?;
            }
            if fut != arg {
                if asyncio::is_native_task_exact(rt, fut) {
                    asyncio::native_task_disable_log_destroy_pending(rt, fut);
                } else {
                    set_attr(rt, fut, &LOG_DESTROY_PENDING, Value::FALSE)?;
                }
            }
            nfuts += 1;
            dict::setitem(rt, arg_to_fut_dict, arg, fut)?;
            if fut_done(rt, fut)? {
                list::append(rt, done_futs_list, fut)?;
            } else {
                if !cur_task.is_none() {
                    call_awaited_by_add(rt, module, fut, cur_task)?;
                }
                if asyncio::is_native_future_exact(rt, fut) {
                    asyncio::native_future_add_done_callback(rt, fut, cb)?;
                } else {
                    call_method(rt, fut, &ADD_DONE_CALLBACK, &[cb])?;
                }
            }
            fut
        };
        list::append(rt, children_list, fut)?;
    }

    cb_set(rt, cb, CB_NFUTS, small(nfuts));
    let gathering_class = GATHERING_FUTURE.get_for(rt, module)?;
    let loop_kw = kwnames(rt, &[&LOOP_KW])?;
    let outer = calls::call(rt, gathering_class, &[children, event_loop], loop_kw)?;
    cb_set(rt, cb, CB_OUTER, outer);

    let done_count = list::len(done_futs_list);
    for index in 0..done_count {
        let Some(fut) = list::item_at(done_futs_list, index) else {
            break;
        };
        gather_cb_call(rt, cb, fut)?;
    }
    Ok(outer)
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.tasks` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    ensure_gather_cb_type(vm)?;
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, ALL)?;
    bind_name(vm, target, "__all__", all)?;
    // import concurrent.futures
    let concurrent_futures = import(vm, "concurrent.futures")?;
    let concurrent = import(vm, "concurrent")?;
    bind_name(vm, target, "concurrent", concurrent)?;
    for name in ["contextvars", "functools", "inspect", "itertools", "math", "types", "weakref"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    let types = lookup(vm, target, "types")?;
    let alias = read(&mut vm.rt, types, "GenericAlias")?;
    bind_name(vm, target, "GenericAlias", alias)?;
    for (name, dotted) in [
        ("base_tasks", "asyncio.base_tasks"),
        ("coroutines", "asyncio.coroutines"),
        ("events", "asyncio.events"),
        ("exceptions", "asyncio.exceptions"),
        ("futures", "asyncio.futures"),
        ("queues", "asyncio.queues"),
        ("timeouts", "asyncio.timeouts"),
    ] {
        import_sibling(vm, target, name, dotted)?;
    }

    // _task_name_counter = itertools.count(1).__next__
    let itertools = lookup(vm, target, "itertools")?;
    let count_fn = read(&mut vm.rt, itertools, "count")?;
    let counter = call(&mut vm.rt, count_fn, &[small(1)])?;
    let next_method = read(&mut vm.rt, counter, "__next__")?;
    bind_name(vm, target, "_task_name_counter", next_method)?;

    // Constants read as default arguments when members instantiate (`wait`).
    for name in ["FIRST_COMPLETED", "FIRST_EXCEPTION", "ALL_COMPLETED"] {
        let value = read(&mut vm.rt, concurrent_futures, name)?;
        bind_name(vm, target, name, value)?;
    }

    // Registry containers.
    let weakref = lookup(vm, target, "weakref")?;
    let weak_set = read(&mut vm.rt, weakref, "WeakSet")?;
    let scheduled = call(&mut vm.rt, weak_set, &[])?;
    bind_name(vm, target, "_scheduled_tasks", scheduled)?;
    let eager = set::new(&mut vm.rt)?;
    bind_name(vm, target, "_eager_tasks", eager)?;
    let current = dict::new(&mut vm.rt)?;
    bind_name(vm, target, "_current_tasks", current)?;

    members::instantiate(vm, target, &members::ASYNCIO__TASKS)?;

    // Save the precompiled `_wrap_awaitable` helper out of the module namespace.
    let wrap_key = intern::intern_static(&mut vm.rt, "_wrap_awaitable")?;
    let wrap_fn = dict::lookup(&mut vm.rt, target.namespace, wrap_key)?.expect("_wrap_awaitable");
    vm.set_state(&WRAP_AWAITABLE, wrap_fn);
    dict::delitem(&mut vm.rt, target.namespace, wrap_key)?;

    // Save _PyTask and pure-Python registry aliases before `_asyncio` replaces them.
    let py_task = lookup(vm, target, "Task")?;
    bind_name(vm, target, "_PyTask", py_task)?;
    for (alias, name) in [
        ("_py_current_task", "current_task"),
        ("_py_register_task", "_register_task"),
        ("_py_register_eager_task", "_register_eager_task"),
        ("_py_unregister_task", "_unregister_task"),
        ("_py_unregister_eager_task", "_unregister_eager_task"),
        ("_py_enter_task", "_enter_task"),
        ("_py_leave_task", "_leave_task"),
        ("_py_swap_current_task", "_swap_current_task"),
        ("_py_all_tasks", "all_tasks"),
    ] {
        let value = lookup(vm, target, name)?;
        bind_name(vm, target, alias, value)?;
    }

    // Native functions of asyncio.tasks.
    bind_natives(vm, target, &FUNCTIONS)?;

    // try: import _asyncio
    // `natives` runs the source while `_asyncio` is blocked.
    let accelerator = import(vm, "_asyncio")?;
    bind_name(vm, target, "_asyncio", accelerator)?;
    let c_task = read(&mut vm.rt, accelerator, "Task")?;
    bind_name(vm, target, "Task", c_task)?;
    bind_name(vm, target, "_CTask", c_task)?;

    // eager_task_factory = create_eager_task_factory(Task)  (after Task = _asyncio.Task!)
    let create_eager = lookup(vm, target, "create_eager_task_factory")?;
    let eager_factory = call(&mut vm.rt, create_eager, &[c_task])?;
    bind_name(vm, target, "eager_task_factory", eager_factory)?;

    for (name, alias) in [
        ("current_task", "_c_current_task"),
        ("_register_task", "_c_register_task"),
        ("_register_eager_task", "_c_register_eager_task"),
        ("_unregister_task", "_c_unregister_task"),
        ("_unregister_eager_task", "_c_unregister_eager_task"),
        ("_enter_task", "_c_enter_task"),
        ("_leave_task", "_c_leave_task"),
        ("_swap_current_task", "_c_swap_current_task"),
        ("all_tasks", "_c_all_tasks"),
    ] {
        let value = read(&mut vm.rt, accelerator, name)?;
        bind_name(vm, target, name, value)?;
        bind_name(vm, target, alias, value)?;
    }
    Ok(())
}
