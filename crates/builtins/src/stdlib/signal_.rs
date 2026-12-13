//! `signal`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): `import
//! _signal`, `from _signal import *`, the `_IntEnum` alias and the source's three
//! `_IntEnum._convert_` calls (`Signals`, `Handlers` and, with `pthread_sigmask`, `Sigmasks`)
//! run in Rust: the filters are the source's lambdas' tests, and each enumeration is made as
//! `_convert_` makes it (`_simple_enum(IntEnum, boundary=KEEP)` over the matching names
//! sorted by value, then name, its members rebound in the module). The functions are the
//! source's, in `signal_/members.py`; `_globals` is bound while their conditions run, and
//! deleted with `_wraps` after, as the source deletes them.

use objects::{Gc, PyResult, dict, list, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, builtin, call, call_kw, import, lookup, members, module_name, star, take};

/// The `signal` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "signal",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// Builds `signal` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    // import _signal; from _signal import *
    let native = import(vm, "_signal")?;
    bind(vm, namespace, "_signal", native)?;
    star(vm, namespace, native)?;
    // from enum import IntEnum as _IntEnum
    let enum_module = import(vm, "enum")?;
    let int_enum = attr(vm, enum_module, "IntEnum")?;
    bind(vm, namespace, "_IntEnum", int_enum)?;
    // _globals = globals()
    bind(vm, namespace, "_globals", namespace.value(&vm.rt))?;
    let module = module_name(vm, namespace)?;
    convert(vm, namespace, module, "Signals", |name| {
        let upper = name.bytes().any(|byte| byte.is_ascii_uppercase())
            && !name.bytes().any(|byte| byte.is_ascii_lowercase());
        (upper && name.starts_with("SIG") && !name.starts_with("SIG_")) || name.starts_with("CTRL_")
    })?;
    convert(vm, namespace, module, "Handlers", |name| matches!(name, "SIG_DFL" | "SIG_IGN"))?;
    // if 'pthread_sigmask' in _globals:
    if lookup(vm, namespace, "pthread_sigmask")?.is_some() {
        convert(vm, namespace, module, "Sigmasks", |name| {
            matches!(name, "SIG_BLOCK" | "SIG_UNBLOCK" | "SIG_SETMASK")
        })?;
    }
    members::instantiate(vm, target, &members::SIGNAL_)?;
    // del _globals, _wraps
    take(vm, namespace, "_globals")?;
    take(vm, namespace, "_wraps")?;
    Ok(())
}

/// `_IntEnum._convert_(name, __name__, filter)`: the enumeration `name` of the module's
/// globals whose names pass `filter`, sorted by value and then name, made by
/// `_simple_enum(IntEnum, boundary=KEEP)`; its members replace the module's globals of their
/// names, and it is bound as `name`.
fn convert(
    vm: &mut VmThread,
    namespace: Gc<dict::Dict>,
    module: Value,
    name: &'static str,
    filter: impl Fn(&str) -> bool,
) -> PyResult<()> {
    // members = [(value, name) ...]: sorting these pairs is sorting by (t[1], t[0])
    let pairs = list::with_capacity(&mut vm.rt, 0)?;
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        let passes = Gc::<string::Str>::exact(key)
            .and_then(|key| string::narrow_units(&key).and_then(|units| core::str::from_utf8(units).ok()).map(&filter))
            .unwrap_or(false);
        if passes {
            let pair = tuple::from_slice(&mut vm.rt, &[value, key])?;
            list::append(&mut vm.rt, pairs, pair)?;
        }
    }
    let sort = attr(vm, pairs.value(&vm.rt), "sort")?;
    call(vm, sort, &[])?;
    // body = {t[0]: t[1] for t in members}; body['__module__'] = module
    let body = dict::with_capacity(&mut vm.rt, list::len(pairs) + 1)?;
    for index in 0..list::len(pairs) {
        let pair = list::item_at(pairs, index).expect("in range");
        let pair = Gc::<tuple::Tuple>::exact(pair).expect("made above");
        dict::setitem(&mut vm.rt, body, tuple::item(pair, 1), tuple::item(pair, 0))?;
    }
    let module_key = objects::intern::intern_static(&mut vm.rt, "__module__")?;
    dict::setitem(&mut vm.rt, body, module_key, module)?;
    // tmp_cls = type(name, (object, ), body)
    let type_type = builtin(vm, "type")?;
    let object = builtin(vm, "object")?;
    let class_name = string::from_str(&mut vm.rt, name)?;
    let bases = tuple::from_slice(&mut vm.rt, &[object])?;
    let temporary = call(vm, type_type, &[class_name, bases, body.value(&vm.rt)])?;
    // cls = _simple_enum(etype=cls, boundary=boundary or KEEP)(tmp_cls)
    let enum_module = import(vm, "enum")?;
    let simple_enum = attr(vm, enum_module, "_simple_enum")?;
    let keep = attr(vm, enum_module, "KEEP")?;
    let int_enum = lookup(vm, namespace, "_IntEnum")?.expect("bound before the conversions");
    let decorator = call_kw(vm, simple_enum, &[], &[("etype", int_enum), ("boundary", keep)])?;
    let class = call(vm, decorator, &[temporary])?;
    // sys.modules[cls.__module__].__dict__.update(cls.__members__)
    let members = attr(vm, class, "__members__")?;
    let update = attr(vm, namespace.value(&vm.rt), "update")?;
    call(vm, update, &[members])?;
    // module_globals[name] = cls
    bind(vm, namespace, name, class)
}
