//! `opcode`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): every statement
//! of the source runs in Rust in its order (the imports, `opname`, the `has*` lists from
//! `_opcode`'s predicates, the intrinsic and constant tables, `_cache_format` and
//! `_inline_cache_entries`). The source has no functions or classes.

use objects::list::List;
use objects::{Gc, PyResult, dict, list, number, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{Data, attr, bind, build, builtin, call, import, lookup, reserve, str_list};

/// The `opcode` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "opcode",
    doc: Some("\nopcode module - potentially shared between dis and other modules which\noperate on bytecodes (e.g. peephole optimizers).\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// `__all__`.
const ALL: [&str; 16] = [
    "cmp_op", "stack_effect", "hascompare", "opname", "opmap", "HAVE_ARGUMENT", "EXTENDED_ARG",
    "hasarg", "hasconst", "hasname", "hasjump", "hasjrel", "hasjabs", "hasfree", "haslocal",
    "hasexc",
];

/// The module's names in the order the source binds them.
const ORDER: [&str; 32] = [
    "__all__", "builtins", "_opcode", "stack_effect", "_specializations", "_specialized_opmap",
    "opmap", "HAVE_ARGUMENT", "MIN_INSTRUMENTED_OPCODE", "EXTENDED_ARG", "opname", "m", "op", "i",
    "cmp_op", "hasarg", "hasconst", "hasname", "hasjump", "hasjrel", "hasjabs", "hasfree",
    "haslocal", "hasexc", "_intrinsic_1_descs", "_intrinsic_2_descs", "_special_method_names",
    "_common_constants", "_nb_ops", "hascompare", "_cache_format", "_inline_cache_entries",
];

/// `cmp_op`.
static CMP_OP: Data = Data::Tuple(&[
    Data::Str("<"), Data::Str("<="), Data::Str("=="), Data::Str("!="), Data::Str(">"), Data::Str(">="),
]);

/// The `has*` lists the source computes from `_opcode`'s predicates, in its order.
const PREDICATES: [(&str, &str); 4] = [
    ("hasarg", "has_arg"),
    ("hasconst", "has_const"),
    ("hasname", "has_name"),
    ("hasjump", "has_jump"),
];

/// The `has*` lists after `hasjrel` and `hasjabs`.
const LATER_PREDICATES: [(&str, &str); 3] = [
    ("hasfree", "has_free"),
    ("haslocal", "has_local"),
    ("hasexc", "has_exc"),
];

/// `_cache_format`.
static CACHE_FORMAT: Data = Data::FrozenDict(&[
    (Data::Str("LOAD_GLOBAL"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("index"), Data::Int(1)),
        (Data::Str("module_keys_version"), Data::Int(1)),
        (Data::Str("builtin_keys_version"), Data::Int(1)),
    ])),
    (Data::Str("BINARY_OP"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("descr"), Data::Int(4)),
    ])),
    (Data::Str("UNPACK_SEQUENCE"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("COMPARE_OP"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("CONTAINS_OP"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("FOR_ITER"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("GET_ITER"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("LOAD_SUPER_ATTR"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("LOAD_ATTR"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("version"), Data::Int(2)),
        (Data::Str("keys_version"), Data::Int(2)),
        (Data::Str("descr"), Data::Int(4)),
    ])),
    (Data::Str("STORE_ATTR"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("version"), Data::Int(2)),
        (Data::Str("index"), Data::Int(1)),
    ])),
    (Data::Str("CALL"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("func_version"), Data::Int(2)),
    ])),
    (Data::Str("CALL_KW"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("func_version"), Data::Int(2)),
    ])),
    (Data::Str("CALL_FUNCTION_EX"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("STORE_SUBSCR"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("SEND"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("JUMP_BACKWARD"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("TO_BOOL"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
        (Data::Str("version"), Data::Int(2)),
    ])),
    (Data::Str("POP_JUMP_IF_TRUE"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("POP_JUMP_IF_FALSE"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("POP_JUMP_IF_NONE"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("POP_JUMP_IF_NOT_NONE"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
    (Data::Str("RESUME"), Data::FrozenDict(&[
        (Data::Str("counter"), Data::Int(1)),
    ])),
]);

/// Builds `opcode` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // import builtins; import _opcode; from _opcode import stack_effect
    let builtins = import(vm, "builtins")?;
    bind(vm, namespace, "builtins", builtins)?;
    let native = import(vm, "_opcode")?;
    bind(vm, namespace, "_opcode", native)?;
    let stack_effect = attr(vm, native, "stack_effect")?;
    bind(vm, namespace, "stack_effect", stack_effect)?;
    // from _opcode_metadata import (_specializations, _specialized_opmap, opmap,
    //                               HAVE_ARGUMENT, MIN_INSTRUMENTED_OPCODE)
    let metadata = import(vm, "_opcode_metadata")?;
    for name in ["_specializations", "_specialized_opmap", "opmap", "HAVE_ARGUMENT", "MIN_INSTRUMENTED_OPCODE"] {
        let value = attr(vm, metadata, name)?;
        bind(vm, namespace, name, value)?;
    }
    let opmap = lookup(vm, namespace, "opmap")?.expect("bound above");
    let specialized = lookup(vm, namespace, "_specialized_opmap")?.expect("bound above");
    // EXTENDED_ARG = opmap['EXTENDED_ARG']
    let key = string::from_str(&mut vm.rt, "EXTENDED_ARG")?;
    let extended_arg = objects::container::getitem(&mut vm.rt, opmap, key)?;
    bind(vm, namespace, "EXTENDED_ARG", extended_arg)?;
    // opname = ['<%r>' % (op,) for op in range(max(opmap.values()) + 1)]
    let values = values_list(vm, opmap)?;
    let max = builtin(vm, "max")?;
    let highest = call(vm, max, &[values.value(&vm.rt)])?;
    let count = number::binary_op(&mut vm.rt, number::BinOp::Add, highest, Value::int(1).expect("one"))?;
    let count = objects::int::to_i64(count).expect("opcodes are small");
    let opname = list::from_slice(&mut vm.rt, &[])?;
    let names = Gc::<List>::exact(opname).expect("a new list");
    for op in 0..count {
        let text = string::from_str(&mut vm.rt, &format!("<{op}>"))?;
        list::append(&mut vm.rt, names, text)?;
    }
    bind(vm, namespace, "opname", opname)?;
    // for m in (opmap, _specialized_opmap):
    //     for op, i in m.items():
    //         opname[i] = op
    // (the loop variables stay bound, as the source's do)
    for table in [opmap, specialized] {
        bind(vm, namespace, "m", table)?;
        let table = frozen_table(table);
        let mut cursor = 0;
        while let Some((op, index)) = dict::next_item(table, &mut cursor) {
            bind(vm, namespace, "op", op)?;
            bind(vm, namespace, "i", index)?;
            list::setitem(&mut vm.rt, names, index, op)?;
        }
    }
    let cmp_op = build(vm, &CMP_OP)?;
    bind(vm, namespace, "cmp_op", cmp_op)?;
    // hasarg = [op for op in opmap.values() if _opcode.has_arg(op)], ...
    for (name, predicate) in PREDICATES {
        let selected = select(vm, native, predicate, values)?;
        bind(vm, namespace, name, selected)?;
    }
    // hasjrel = hasjump; hasjabs = []
    let hasjump = lookup(vm, namespace, "hasjump")?.expect("bound above");
    bind(vm, namespace, "hasjrel", hasjump)?;
    let hasjabs = list::from_slice(&mut vm.rt, &[])?;
    bind(vm, namespace, "hasjabs", hasjabs)?;
    for (name, predicate) in LATER_PREDICATES {
        let selected = select(vm, native, predicate, values)?;
        bind(vm, namespace, name, selected)?;
    }
    for (name, function) in [
        ("_intrinsic_1_descs", "get_intrinsic1_descs"),
        ("_intrinsic_2_descs", "get_intrinsic2_descs"),
        ("_special_method_names", "get_special_method_names"),
    ] {
        let function = attr(vm, native, function)?;
        let value = call(vm, function, &[])?;
        bind(vm, namespace, name, value)?;
    }
    // _common_constants = [builtins.AssertionError, ..., None, "", True, False, -1]
    let constants = list::from_slice(&mut vm.rt, &[])?;
    let entries = Gc::<List>::exact(constants).expect("a new list");
    for name in ["AssertionError", "NotImplementedError", "tuple", "all", "any", "list", "set"] {
        let value = attr(vm, builtins, name)?;
        list::append(&mut vm.rt, entries, value)?;
    }
    let empty = string::from_str(&mut vm.rt, "")?;
    let minus_one = Value::int(-1).expect("a small int");
    for value in [Value::NONE, empty, Value::TRUE, Value::FALSE, minus_one] {
        list::append(&mut vm.rt, entries, value)?;
    }
    bind(vm, namespace, "_common_constants", constants)?;
    let get_nb_ops = attr(vm, native, "get_nb_ops")?;
    let nb_ops = call(vm, get_nb_ops, &[])?;
    bind(vm, namespace, "_nb_ops", nb_ops)?;
    // hascompare = [opmap["COMPARE_OP"]]
    let key = string::from_str(&mut vm.rt, "COMPARE_OP")?;
    let compare_op = objects::container::getitem(&mut vm.rt, opmap, key)?;
    let hascompare = list::from_slice(&mut vm.rt, &[compare_op])?;
    bind(vm, namespace, "hascompare", hascompare)?;
    let cache_format = build(vm, &CACHE_FORMAT)?;
    bind(vm, namespace, "_cache_format", cache_format)?;
    // _inline_cache_entries = frozendict({name: sum(value.values()) for (name, value) in
    //                                     _cache_format.items()})
    let sum = builtin(vm, "sum")?;
    let entries = dict::new(&mut vm.rt)?;
    let table = Gc::<dict::Dict>::exact(entries).expect("a new dict");
    let formats = frozen_table(cache_format);
    let mut cursor = 0;
    while let Some((name, value)) = dict::next_item(formats, &mut cursor) {
        let sizes = values_list(vm, value)?;
        let total = call(vm, sum, &[sizes.value(&vm.rt)])?;
        dict::setitem(&mut vm.rt, table, name, total)?;
    }
    let inline = dict::frozen_from_dict(&mut vm.rt, table)?;
    bind(vm, namespace, "_inline_cache_entries", inline)
}

/// The table of the frozendict `value` (the port's own tables, and `_opcode_metadata`'s).
fn frozen_table(value: Value) -> Gc<dict::Dict> {
    dict::frozen_storage(value).expect("a frozendict")
}

/// `list(mapping.values())` of the frozendict `mapping`.
fn values_list(vm: &mut VmThread, mapping: Value) -> PyResult<Gc<List>> {
    let made = list::from_slice(&mut vm.rt, &[])?;
    let values = Gc::<List>::exact(made).expect("a new list");
    let table = frozen_table(mapping);
    let mut cursor = 0;
    while let Some((_, value)) = dict::next_item(table, &mut cursor) {
        list::append(&mut vm.rt, values, value)?;
    }
    Ok(values)
}

/// `[op for op in values if _opcode.<predicate>(op)]`.
fn select(vm: &mut VmThread, native: Value, predicate: &'static str, values: Gc<List>) -> PyResult<Value> {
    let predicate = attr(vm, native, predicate)?;
    let made = list::from_slice(&mut vm.rt, &[])?;
    let selected = Gc::<List>::exact(made).expect("a new list");
    for index in 0..list::len(values) {
        let op = list::item_at(values, index).expect("in range");
        let keep = call(vm, predicate, &[op])?;
        if objects::number::truthy(&mut vm.rt, keep)? {
            list::append(&mut vm.rt, selected, op)?;
        }
    }
    Ok(made)
}
