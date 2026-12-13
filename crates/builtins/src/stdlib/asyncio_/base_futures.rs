//! `asyncio.base_futures`: the port of the pinned library's `asyncio/base_futures.py` (ADR 0217,
//! roadmap 3.19). `isfuture` is a Rust native; `_format_callbacks`, `_future_repr_info` and
//! `_future_repr` stay precompiled in `base_futures/members.py`.

use objects::{MethodDef, NativeFn, TypeFlags, intern, mro, string, tuple};
use vm::VmThread;
use vm::binding::{Gc, PyResult, Rt, Signature, Value};
use vm::import::{LibraryPort, PortModule};

use super::support::{
    self, ModuleFn, bind_name, bind_natives, get, get_opt, import, import_sibling, names,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.base_futures",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "reprlib",
    "format_helpers",
    "_PENDING",
    "_CANCELLED",
    "_FINISHED",
    "isfuture",
    "_format_callbacks",
    "_future_repr_info",
    "_future_repr",
];

names! {
    CLASS = "__class__";
    FUTURE_BLOCKING = "_asyncio_future_blocking";
}

static ISFUTURE_FN: ModuleFn<1> = ModuleFn {
    signature: Signature {
        qualname: "isfuture",
        receiver: false,
        params: &["obj"],
        positional_only: 0,
        positional: 1,
        defaults: 0,
        var_positional: false,
        var_keyword: false,
    },
};

const DOC_ISFUTURE: &str = "isfuture(obj)\n--\n\nCheck for a Future.\n\nThis returns True when obj is a Future instance or is advertising\nitself as duck-type compatible by setting _asyncio_future_blocking.\nSee comment in Future for more details.\n";

static FUNCTIONS: [MethodDef; 1] = [
    MethodDef::method("isfuture", NativeFn::Keywords(isfuture_entry)).with_doc(DOC_ISFUTURE),
];

/// Whether `value` is this port's native `isfuture` function.
pub(super) fn is_isfuture_fn(value: Value) -> bool {
    Gc::<objects::descr::NativeFunction>::downcast(value)
        .is_some_and(|func| core::ptr::eq(func.def(), &FUNCTIONS[0]))
}

/// `asyncio.base_futures.isfuture(obj)`.
pub(super) fn is_future(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    if crate::stdlib::asyncio::is_native_future_exact(rt, obj) {
        return Ok(true);
    }
    let ty = rt.type_of(obj);
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        let key = FUTURE_BLOCKING.get(rt)?;
        let key = Gc::<string::Str>::exact(key).expect("interned name");
        if mro::lookup_cached(rt, ty, key).is_none() {
            return Ok(false);
        }
        let blocking = get(rt, obj, &FUTURE_BLOCKING)?;
        return Ok(!blocking.is_none());
    }
    let class = get(rt, obj, &CLASS)?;
    if get_opt(rt, class, &FUTURE_BLOCKING)?.is_none() {
        return Ok(false);
    }
    let blocking = get(rt, obj, &FUTURE_BLOCKING)?;
    Ok(!blocking.is_none())
}

fn isfuture_entry(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = ISFUTURE_FN.bind(rt, args, names)?;
    let [obj] = bound.params;
    is_future(rt, obj).map(Value::from_bool)
}

/// Builds `asyncio.base_futures` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = tuple::from_slice(&mut vm.rt, &[])?;
    bind_name(vm, target, "__all__", all)?;
    let reprlib = import(vm, "reprlib")?;
    bind_name(vm, target, "reprlib", reprlib)?;
    import_sibling(vm, target, "format_helpers", "asyncio.format_helpers")?;
    for (name, value) in [
        ("_PENDING", "PENDING"),
        ("_CANCELLED", "CANCELLED"),
        ("_FINISHED", "FINISHED"),
    ] {
        let text = intern::intern_static(&mut vm.rt, value)?;
        bind_name(vm, target, name, text)?;
    }
    bind_natives(vm, target, &FUNCTIONS)?;
    members::instantiate(vm, target, &members::ASYNCIO__BASE_FUTURES)
}
