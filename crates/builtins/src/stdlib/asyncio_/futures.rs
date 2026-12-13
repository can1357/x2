//! `asyncio.futures`: the port of the pinned library's `asyncio/futures.py` (ADR 0217, roadmap
//! 3.19). `_get_loop` and `_set_result_unless_cancelled` are Rust natives; `_PyFuture`,
//! `wrap_future`, the `concurrent.futures` chaining helpers and the pure-Python `awaited_by`
//! functions stay precompiled in `futures/members.py`. `Future`, `future_add_to_awaited_by`
//! and `future_discard_from_awaited_by` are `_asyncio`'s after the module's `import _asyncio`.

use objects::number::{self, BinOp};
use objects::{MethodDef, NativeFn};
use vm::VmThread;
use vm::binding::{Gc, PyResult, Rt, Signature, Value};
use vm::import::{LibraryPort, PortModule};

use super::support::{
    self, ModuleFn, bind_name, bind_natives, call, call_method, get, get_opt, import,
    import_sibling, lookup, names, read, small, str_tuple, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.futures",
    doc: Some("A Future class similar to the one in PEP 3148."),
    imports: &[],
    natives: &["_asyncio"],
    exec,
};

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "concurrent",
    "contextvars",
    "logging",
    "sys",
    "GenericAlias",
    "base_futures",
    "events",
    "exceptions",
    "format_helpers",
    "isfuture",
    "_PENDING",
    "_CANCELLED",
    "_FINISHED",
    "STACK_DEBUG",
    "Future",
    "_PyFuture",
    "_get_loop",
    "_set_result_unless_cancelled",
    "_convert_future_exc",
    "_set_concurrent_future_state",
    "_copy_future_state",
    "_chain_future",
    "wrap_future",
    "future_add_to_awaited_by",
    "future_discard_from_awaited_by",
    "_py_future_add_to_awaited_by",
    "_py_future_discard_from_awaited_by",
    "_asyncio",
    "_CFuture",
    "_c_future_add_to_awaited_by",
    "_c_future_discard_from_awaited_by",
];

names! {
    GET_LOOP = "get_loop";
    LOOP_ATTR = "_loop";
    CANCELLED = "cancelled";
    SET_RESULT = "set_result";
}

static GET_LOOP_FN: ModuleFn<1> = ModuleFn {
    signature: Signature {
        qualname: "_get_loop",
        receiver: false,
        params: &["fut"],
        positional_only: 0,
        positional: 1,
        defaults: 0,
        var_positional: false,
        var_keyword: false,
    },
};

static SET_RESULT_UNLESS_CANCELLED_FN: ModuleFn<2> = ModuleFn {
    signature: Signature {
        qualname: "_set_result_unless_cancelled",
        receiver: false,
        params: &["fut", "result"],
        positional_only: 0,
        positional: 2,
        defaults: 0,
        var_positional: false,
        var_keyword: false,
    },
};

static FUNCTIONS: [MethodDef; 2] = [
    MethodDef::method("_get_loop", NativeFn::Keywords(get_loop_entry))
        .with_doc("_get_loop(fut)\n--\n\n"),
    MethodDef::method(
        "_set_result_unless_cancelled",
        NativeFn::Keywords(set_result_unless_cancelled_entry),
    )
    .with_doc("_set_result_unless_cancelled(fut, result)\n--\n\nHelper setting the result only if the future was not cancelled."),
];

/// Whether `value` is this port's native `_get_loop` function.
pub(super) fn is_get_loop_fn(value: Value) -> bool {
    Gc::<objects::descr::NativeFunction>::downcast(value)
        .is_some_and(|func| core::ptr::eq(func.def(), &FUNCTIONS[0]))
}

/// `asyncio.futures._get_loop(fut)`.
pub(super) fn future_get_loop(rt: &mut Rt, fut: Value) -> PyResult<Value> {
    if crate::stdlib::asyncio::is_native_future_exact(rt, fut) {
        return crate::stdlib::asyncio::native_future_loop(rt, fut);
    }
    if let Some(get_loop) = get_opt(rt, fut, &GET_LOOP)? {
        return call(rt, get_loop, &[]);
    }
    get(rt, fut, &LOOP_ATTR)
}

fn get_loop_entry(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = GET_LOOP_FN.bind(rt, args, names)?;
    let [fut] = bound.params;
    future_get_loop(rt, fut)
}

fn set_result_unless_cancelled_entry(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let bound = SET_RESULT_UNLESS_CANCELLED_FN.bind(rt, args, names)?;
    let [fut, result] = bound.params;
    if crate::stdlib::asyncio::is_native_future_exact(rt, fut)
        && !crate::stdlib::asyncio::is_native_task_exact(rt, fut)
    {
        if !crate::stdlib::asyncio::native_future_cancelled(rt, fut) {
            crate::stdlib::asyncio::native_future_set_result(rt, fut, result)?;
        }
        return Ok(Value::NONE);
    }
    let cancelled = call_method(rt, fut, &CANCELLED, &[])?;
    if !truthy(rt, cancelled)? {
        call_method(rt, fut, &SET_RESULT, &[result])?;
    }
    Ok(Value::NONE)
}

/// Builds `asyncio.futures` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(
        &mut vm.rt,
        &[
            "Future",
            "wrap_future",
            "isfuture",
            "future_add_to_awaited_by",
            "future_discard_from_awaited_by",
        ],
    )?;
    bind_name(vm, target, "__all__", all)?;
    // import concurrent.futures
    import(vm, "concurrent.futures")?;
    let concurrent = import(vm, "concurrent")?;
    bind_name(vm, target, "concurrent", concurrent)?;
    for name in ["contextvars", "logging", "sys"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    let types = import(vm, "types")?;
    let alias = read(&mut vm.rt, types, "GenericAlias")?;
    bind_name(vm, target, "GenericAlias", alias)?;
    let base_futures = import_sibling(vm, target, "base_futures", "asyncio.base_futures")?;
    import_sibling(vm, target, "events", "asyncio.events")?;
    import_sibling(vm, target, "exceptions", "asyncio.exceptions")?;
    import_sibling(vm, target, "format_helpers", "asyncio.format_helpers")?;
    for name in ["isfuture", "_PENDING", "_CANCELLED", "_FINISHED"] {
        let value = read(&mut vm.rt, base_futures, name)?;
        bind_name(vm, target, name, value)?;
    }
    let logging = lookup(vm, target, "logging")?;
    let debug = read(&mut vm.rt, logging, "DEBUG")?;
    let stack_debug = number::binary_op(&mut vm.rt, BinOp::Sub, debug, small(1))?;
    bind_name(vm, target, "STACK_DEBUG", stack_debug)?;

    members::instantiate(vm, target, &members::ASYNCIO__FUTURES)?;
    let py_future = lookup(vm, target, "Future")?;
    bind_name(vm, target, "_PyFuture", py_future)?;
    bind_natives(vm, target, &FUNCTIONS)?;

    for (alias, name) in [
        ("_py_future_add_to_awaited_by", "future_add_to_awaited_by"),
        ("_py_future_discard_from_awaited_by", "future_discard_from_awaited_by"),
    ] {
        let value = lookup(vm, target, name)?;
        bind_name(vm, target, alias, value)?;
    }

    // try: import _asyncio
    // `natives` runs the source while `_asyncio` is blocked.
    let accelerator = import(vm, "_asyncio")?;
    bind_name(vm, target, "_asyncio", accelerator)?;
    let c_future = read(&mut vm.rt, accelerator, "Future")?;
    bind_name(vm, target, "Future", c_future)?;
    bind_name(vm, target, "_CFuture", c_future)?;
    let c_add = read(&mut vm.rt, accelerator, "future_add_to_awaited_by")?;
    bind_name(vm, target, "future_add_to_awaited_by", c_add)?;
    bind_name(vm, target, "_c_future_add_to_awaited_by", c_add)?;
    let c_discard = read(&mut vm.rt, accelerator, "future_discard_from_awaited_by")?;
    bind_name(vm, target, "future_discard_from_awaited_by", c_discard)?;
    bind_name(vm, target, "_c_future_discard_from_awaited_by", c_discard)?;
    Ok(())
}
