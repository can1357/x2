//! `asyncio.coroutines`: the port of the pinned library's `asyncio/coroutines.py` (ADR 0217,
//! roadmap 3.19). `iscoroutine` is a Rust native over the module's `_COROUTINE_TYPES` and
//! `_iscoroutine_typecache`; `iscoroutinefunction` (which warns through `warnings._deprecated`),
//! `_is_debug_mode`, `_iscoroutinefunction` and `_format_coroutine` stay precompiled in
//! `coroutines/members.py`.

use objects::{BuiltinType, MethodDef, NativeFn, set, tuple};
use vm::VmThread;
use vm::binding::{Gc, PyResult, Rt, Signature, Value};
use vm::import::{LibraryPort, PortModule};

use super::support::{
    self, ModuleFn, bind_name, bind_natives, call, call_method, globals, import, isinstance,
    names, read, str_tuple,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.coroutines",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "collections",
    "inspect",
    "os",
    "sys",
    "types",
    "_is_debug_mode",
    "_is_coroutine",
    "iscoroutinefunction",
    "_iscoroutinefunction",
    "_COROUTINE_TYPES",
    "_iscoroutine_typecache",
    "iscoroutine",
    "_format_coroutine",
];

names! {
    ADD = "add";
}

globals! { "asyncio.coroutines":
    COROUTINE_TYPES = "_COROUTINE_TYPES";
    TYPECACHE = "_iscoroutine_typecache";
}

static ISCOROUTINE_FN: ModuleFn<1> = ModuleFn {
    signature: Signature {
        qualname: "iscoroutine",
        receiver: false,
        params: &["obj"],
        positional_only: 0,
        positional: 1,
        defaults: 0,
        var_positional: false,
        var_keyword: false,
    },
};

static FUNCTIONS: [MethodDef; 1] = [
    MethodDef::method("iscoroutine", NativeFn::Keywords(iscoroutine_entry))
        .with_doc("iscoroutine(obj)\n--\n\nReturn True if obj is a coroutine object."),
];

/// Whether `value` is this port's native `iscoroutine` function.
pub(super) fn is_iscoroutine_fn(value: Value) -> bool {
    Gc::<objects::descr::NativeFunction>::downcast(value)
        .is_some_and(|func| core::ptr::eq(func.def(), &FUNCTIONS[0]))
}

/// `asyncio.coroutines.iscoroutine(obj)` against `module`'s globals.
pub(super) fn check_iscoroutine(rt: &mut Rt, module: Value, obj: Value) -> PyResult<bool> {
    let cache = TYPECACHE.get_for(rt, module)?;
    let ty = rt.type_of(obj).value(rt);
    let cached = if rt.is_exact(cache, BuiltinType::Set) {
        set::contains_any(rt, cache, ty)?
    } else {
        objects::container::contains(rt, cache, ty)?
    };
    if cached {
        return Ok(true);
    }
    let types = COROUTINE_TYPES.get_for(rt, module)?;
    if isinstance(rt, obj, types)? {
        if objects::container::len(rt, cache)? < 100 {
            if rt.is_exact(cache, BuiltinType::Set) {
                set::add_any(rt, cache, ty)?;
            } else {
                call_method(rt, cache, &ADD, &[ty])?;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn iscoroutine_entry(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = ISCOROUTINE_FN.bind(rt, args, names)?;
    let [obj] = bound.params;
    check_iscoroutine(rt, module, obj).map(Value::from_bool)
}

/// Builds `asyncio.coroutines` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, &["iscoroutinefunction", "iscoroutine"])?;
    bind_name(vm, target, "__all__", all)?;
    // import collections.abc
    let collections_abc = import(vm, "collections.abc")?;
    let collections = import(vm, "collections")?;
    bind_name(vm, target, "collections", collections)?;
    for name in ["inspect", "os", "sys"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    let types = import(vm, "types")?;
    bind_name(vm, target, "types", types)?;
    let obj_type = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
    let marker = call(&mut vm.rt, obj_type, &[])?;
    bind_name(vm, target, "_is_coroutine", marker)?;
    let coro_type = read(&mut vm.rt, types, "CoroutineType")?;
    let abc_coro = read(&mut vm.rt, collections_abc, "Coroutine")?;
    let coro_types = tuple::from_slice(&mut vm.rt, &[coro_type, abc_coro])?;
    bind_name(vm, target, "_COROUTINE_TYPES", coro_types)?;
    let typecache = set::new(&mut vm.rt)?;
    bind_name(vm, target, "_iscoroutine_typecache", typecache)?;
    bind_natives(vm, target, &FUNCTIONS)?;
    members::instantiate(vm, target, &members::ASYNCIO__COROUTINES)
}
