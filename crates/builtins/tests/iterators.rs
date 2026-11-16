//! Tests builtin iterators.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, attribute,
    call, container, instance, int, intern, list, number,
};
use vm::{Driver, VmThread};

#[derive(Clone, Copy)]
enum Collection {
    Normal,
    Stress,
}

fn start(collection: Collection) -> Box<VmThread> {
    let config = support::config(
        Driver::Match,
        false,
        matches!(collection, Collection::Stress),
    );
    let mut vm = support::start(config);
    let name = intern::intern_static(&mut vm.rt, "builtins").expect("module name");
    let module = vm::module::new(&mut vm.rt, name).expect("module");
    let namespace = vm::module::namespace(module).value(&vm.rt);
    vm.set_builtins(namespace);
    let module = module.value(&vm.rt);
    builtins::iterators::install(&mut vm, module).expect("iterator types");
    vm
}

fn builtin(vm: &mut VmThread, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("name");
    let namespace = Gc::<Dict>::downcast(vm.builtins()).expect("builtins");
    dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("builtin")
}

fn invoke(
    vm: &mut VmThread,
    name: &'static str,
    args: &[Value],
    keywords: &[&'static str],
) -> PyResult<Value> {
    let callable = builtin(vm, name);
    let names = support::kw(vm, keywords);
    call::call(&mut vm.rt, callable, args, names)
}

fn make(vm: &mut VmThread, name: &'static str, args: &[Value], keywords: &[&'static str]) -> Value {
    invoke(vm, name, args, keywords).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
}

fn raw_next(vm: &mut VmThread, iterator: Value) -> PyResult<Value> {
    call::call_slot(&mut vm.rt, Slot::Next, iterator, &[]).map(|value| value.expect("__next__"))
}

fn next_repr(vm: &mut VmThread, iterator: Value) -> String {
    let value =
        raw_next(vm, iterator).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    support::repr_of(vm, value)
}

fn drain(vm: &mut VmThread, iterator: Value) -> String {
    let values = list::from_slice(&mut vm.rt, &[]).expect("output");
    let output = Gc::<list::List>::downcast(values).expect("list");
    while let Some(item) = container::next(&mut vm.rt, iterator)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
    {
        list::append(&mut vm.rt, output, item).expect("append");
    }
    support::repr_of(vm, values)
}

fn error(vm: &mut VmThread, result: PyResult<Value>, expected: &str) {
    assert!(result.is_err(), "expected {expected}");
    assert_eq!(support::describe_pending(vm), expected);
}

fn sequence(vm: &mut VmThread, values: &[i64]) -> Value {
    let values: Vec<Value> = values.iter().copied().map(support::int).collect();
    // Only immediate ints are in this unrooted buffer.
    tuple::from_slice(&mut vm.rt, &values).expect("tuple")
}

fn method(vm: &mut VmThread, receiver: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    let method = attribute::getattr(&mut vm.rt, receiver, key)?;
    call::call(&mut vm.rt, method, &[], Value::NONE)
}

#[test]
fn enumerate_counts_cross_immediate_and_machine_integer_boundaries() {
    for collection in [Collection::Normal, Collection::Stress] {
        let mut vm = start(collection);
        for text in [
            "140737488355326",
            "9223372036854775807",
            "1000000000000000000000000000000",
            "-9223372036854775809",
        ] {
            let count = int::from_str_radix(&mut vm.rt, text, 10).expect("start");
            let source = sequence(&mut vm, &[4, 5, 6]);
            let iterator = make(&mut vm, "enumerate", &[source, count], &["start"]);
            // Assert CPython oracle output, not just an internally incremented value.
            let expected = match text {
                "140737488355326" => {
                    "[(140737488355326, 4), (140737488355327, 5), (140737488355328, 6)]"
                }
                "9223372036854775807" => {
                    "[(9223372036854775807, 4), (9223372036854775808, 5), (9223372036854775809, 6)]"
                }
                "1000000000000000000000000000000" => {
                    "[(1000000000000000000000000000000, 4), (1000000000000000000000000000001, 5), (1000000000000000000000000000002, 6)]"
                }
                _ => {
                    "[(-9223372036854775809, 4), (-9223372036854775808, 5), (-9223372036854775807, 6)]"
                }
            };
            assert_eq!(drain(&mut vm, iterator), expected);
        }
    }
}

#[test]
fn constructor_signatures_match_cpython() {
    let mut vm = start(Collection::Stress);
    let empty = sequence(&mut vm, &[]);
    for (name, args, names, expected) in [
        (
            "enumerate",
            vec![],
            vec![],
            "TypeError: enumerate() missing required argument 'iterable'",
        ),
        (
            "enumerate",
            vec![empty],
            vec!["start"],
            "TypeError: 'start' is an invalid keyword argument for enumerate()",
        ),
        (
            "enumerate",
            vec![empty, empty],
            vec!["iterable"],
            "TypeError: 'iterable' is an invalid keyword argument for enumerate()",
        ),
        (
            "enumerate",
            vec![empty, empty, empty],
            vec![],
            "TypeError: enumerate() takes at most 2 arguments (3 given)",
        ),
        (
            "map",
            vec![],
            vec![],
            "TypeError: map() must have at least two arguments.",
        ),
        (
            "map",
            vec![Value::NONE, empty, Value::TRUE, Value::FALSE],
            vec!["strict", "bad"],
            "TypeError: map() takes at most 1 keyword argument (2 given)",
        ),
        (
            "zip",
            vec![empty],
            vec!["bad"],
            "TypeError: zip() got an unexpected keyword argument 'bad'",
        ),
        (
            "filter",
            vec![],
            vec![],
            "TypeError: filter expected 2 arguments, got 0",
        ),
        (
            "filter",
            vec![Value::NONE, empty, Value::TRUE],
            vec!["bad"],
            "TypeError: filter() takes no keyword arguments",
        ),
        (
            "reversed",
            vec![],
            vec![],
            "TypeError: reversed expected 1 argument, got 0",
        ),
        (
            "reversed",
            vec![support::int(1)],
            vec![],
            "TypeError: 'int' object is not reversible",
        ),
        (
            "reversed",
            vec![empty, Value::TRUE],
            vec!["bad"],
            "TypeError: reversed() takes no keyword arguments",
        ),
    ] {
        // `empty` is also a native-stack root while argument vectors are in use.
        let result = invoke(&mut vm, name, &args, &names);
        error(&mut vm, result, expected);
    }
    let iterator = make(
        &mut vm,
        "enumerate",
        &[support::int(7), empty],
        &["start", "iterable"],
    );
    assert_eq!(drain(&mut vm, iterator), "[]");
}

#[test]
fn map_multiple_inputs_filter_none_and_large_zip_rows() {
    let mut vm = start(Collection::Stress);
    let a = sequence(&mut vm, &[0, 1, 2]);
    let b = sequence(&mut vm, &[10, 20]);
    let add = objects::descr::new_native_function(&mut vm.rt, &ADD, Value::NONE).expect("add");
    let mapped = make(&mut vm, "map", &[add, a, b], &[]);
    assert_eq!(drain(&mut vm, mapped), "[10, 21]");
    let filtered = make(&mut vm, "filter", &[Value::NONE, a], &[]);
    assert_eq!(drain(&mut vm, filtered), "[1, 2]");
    let bool_type = vm.rt.ty(BuiltinType::Bool).value(&vm.rt);
    let filtered = make(&mut vm, "filter", &[bool_type, a], &[]);
    assert_eq!(drain(&mut vm, filtered), "[1, 2]");
    let arguments = [a; 12];
    let zipped = make(&mut vm, "zip", &arguments, &[]);
    assert_eq!(
        next_repr(&mut vm, zipped),
        "(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)"
    );
    assert_eq!(
        next_repr(&mut vm, zipped),
        "(1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1)"
    );
    let mapped = make(&mut vm, "map", &[Value::NONE, a], &[]);
    let result = raw_next(&mut vm, mapped);
    error(
        &mut vm,
        result,
        "TypeError: 'NoneType' object is not callable",
    );
    // Calling a noncallable is lazy, and the failed call has consumed its input.
    let result = raw_next(&mut vm, mapped);
    error(
        &mut vm,
        result,
        "TypeError: 'NoneType' object is not callable",
    );
}

fn add(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    number::binary_op(rt, objects::BinOp::Add, args[0], args[1])
}
static ADD: MethodDef = MethodDef::method(
    "add",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: add,
    },
);

#[test]
fn strict_zip_and_map_report_each_mismatch_and_keep_consuming() {
    for collection in [Collection::Normal, Collection::Stress] {
        let mut vm = start(collection);
        for name in ["zip", "map"] {
            for (left, middle, right, relation, argument, previous) in [
                (&[][..], &[1][..], &[][..], "longer", 2, "argument 1"),
                (&[1][..], &[][..], &[1][..], "shorter", 2, "argument 1"),
                (&[1][..], &[1][..], &[][..], "shorter", 3, "arguments 1-2"),
                (&[][..], &[][..], &[1][..], "longer", 3, "arguments 1-2"),
            ] {
                let a = sequence(&mut vm, left);
                let b = sequence(&mut vm, middle);
                let c = sequence(&mut vm, right);
                let iterator = if name == "zip" {
                    make(&mut vm, name, &[a, b, c, Value::TRUE], &["strict"])
                } else {
                    make(
                        &mut vm,
                        name,
                        &[Value::NONE, a, b, c, Value::TRUE],
                        &["strict"],
                    )
                };
                let result = raw_next(&mut vm, iterator);
                error(
                    &mut vm,
                    result,
                    &format!(
                        "ValueError: {name}() argument {argument} is {relation} than {previous}"
                    ),
                );
                if !left.is_empty() && middle.is_empty() && !right.is_empty() {
                    let result = raw_next(&mut vm, iterator);
                    error(
                        &mut vm,
                        result,
                        &format!("ValueError: {name}() argument 3 is longer than arguments 1-2"),
                    );
                }
                assert!(
                    container::next(&mut vm.rt, iterator)
                        .expect("done")
                        .is_none()
                );
            }
        }
    }
}

fn fields(rt: &Rt, this: Value) -> objects::Fields {
    rt.fields(this).expect("probe state")
}

fn log(rt: &mut Rt, this: Value, base: i64) -> PyResult<()> {
    let state = fields(rt, this);
    let output = Gc::<list::List>::downcast(state.get(2)).expect("events");
    list::append(rt, output, support::int(base + state.get(3).as_int()))
}

fn script_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 10)?;
    Ok(this)
}

fn script_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 100)?;
    let state = fields(rt, this);
    let source = Gc::<Tuple>::downcast(state.get(0)).expect("script");
    let index = state.get(1).as_int() as usize;
    state.set(rt, 1, support::int(index as i64 + 1));
    let item = if index < tuple::len(source) {
        tuple::item(source, index)
    } else {
        Value::NONE
    };
    if item.is_none() {
        Err(rt.raise(Exc::StopIteration, "payload"))
    } else {
        Ok(item)
    }
}

fn script(rt: &mut Rt, items: Value, events: Value, id: i64) -> Value {
    let ty = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "Script",
            module: "test",
            doc: None,
            layout: instance::layout(4),
            flags: TypeFlags::BASE_TYPE,
            methods: SCRIPT_METHODS,
        },
        &[],
    )
    .expect("script type");
    let value = instance::new(rt, ty).expect("script");
    let state = fields(rt, value);
    state.set(rt, 0, items);
    state.set(rt, 1, support::int(0));
    state.set(rt, 2, events);
    state.set(rt, 3, support::int(id));
    value
}
fn script_index(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 200)?;
    Ok(support::int(7))
}
fn script_bool(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 300)?;
    Ok(Value::TRUE)
}
static SCRIPT_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(script_iter)),
    MethodDef::method("__next__", NativeFn::NoArgs(script_next)),
    MethodDef::method("__index__", NativeFn::NoArgs(script_index)),
    MethodDef::method("__bool__", NativeFn::NoArgs(script_bool)),
];

#[test]
fn constructor_protocols_run_once_in_cpython_order() {
    let mut vm = start(Collection::Stress);
    let events = list::from_slice(&mut vm.rt, &[]).expect("events");
    let items = sequence(&mut vm, &[5]);
    let input = script(&mut vm.rt, items, events, 1);
    let enumerated = make(&mut vm, "enumerate", &[input, input], &[]);
    assert_eq!(support::repr_of(&mut vm, events), "[201, 11]");
    assert_eq!(next_repr(&mut vm, enumerated), "(7, 5)");

    for name in ["zip", "map"] {
        let events = list::from_slice(&mut vm.rt, &[]).expect("events");
        let input = script(&mut vm.rt, items, events, 1);
        let iterator = if name == "zip" {
            make(&mut vm, name, &[input, input], &["strict"])
        } else {
            let int_type = vm.rt.ty(BuiltinType::Int).value(&vm.rt);
            make(&mut vm, name, &[int_type, input, input], &["strict"])
        };
        assert_eq!(support::repr_of(&mut vm, events), "[301, 11]");
        let _ = raw_next(&mut vm, iterator).expect("first");
        assert_eq!(support::repr_of(&mut vm, events), "[301, 11, 101]");
    }
}

#[test]
fn wrappers_preserve_stopiteration_payloads_and_nonsticky_exhaustion() {
    let mut vm = start(Collection::Stress);
    for name in ["enumerate", "zip", "map", "filter"] {
        let events = list::from_slice(&mut vm.rt, &[]).expect("log");
        let items = tuple::from_slice(&mut vm.rt, &[support::int(1), Value::NONE, support::int(3)])
            .expect("script");
        let input = script(&mut vm.rt, items, events, 1);
        let iterator = match name {
            "map" => {
                let int_type = vm.rt.ty(BuiltinType::Int).value(&vm.rt);
                make(&mut vm, name, &[int_type, input], &[])
            }
            "filter" => make(&mut vm, name, &[Value::NONE, input], &[]),
            _ => make(&mut vm, name, &[input], &[]),
        };
        assert_eq!(support::repr_of(&mut vm, events), "[11]");
        let _ = raw_next(&mut vm, iterator).expect("first");
        let result = raw_next(&mut vm, iterator);
        error(&mut vm, result, "StopIteration: payload");
        let result = raw_next(&mut vm, iterator).expect("resumes");
        let expected = match name {
            "enumerate" => "(1, 3)",
            "zip" => "(3,)",
            _ => "3",
        };
        assert_eq!(support::repr_of(&mut vm, result), expected);
    }
}

#[test]
fn zip_and_map_are_lazy_and_advance_inputs_left_to_right() {
    let mut vm = start(Collection::Stress);
    for name in ["zip", "map"] {
        let events = list::from_slice(&mut vm.rt, &[]).expect("log");
        let items = sequence(&mut vm, &[1]);
        let a = script(&mut vm.rt, items, events, 1);
        let b = script(&mut vm.rt, items, events, 2);
        let iterator = if name == "zip" {
            make(&mut vm, name, &[a, b], &[])
        } else {
            let add =
                objects::descr::new_native_function(&mut vm.rt, &ADD, Value::NONE).expect("add");
            make(&mut vm, name, &[add, a, b], &[])
        };
        assert_eq!(support::repr_of(&mut vm, events), "[11, 12]");
        let _ = raw_next(&mut vm, iterator).expect("row");
        assert_eq!(support::repr_of(&mut vm, events), "[11, 12, 101, 102]");
        let result = raw_next(&mut vm, iterator);
        error(&mut vm, result, "StopIteration: payload");
        assert_eq!(support::repr_of(&mut vm, events), "[11, 12, 101, 102, 101]");
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn seq_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(0))
}
fn seq_getitem(rt: &mut Rt, this: Value, index: Value) -> PyResult<Value> {
    if index == fields(rt, this).get(1) {
        return Err(rt.raise(Exc::IndexError, "shrank"));
    }
    Ok(index)
}
fn fail_getitem(rt: &mut Rt, _this: Value, _index: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "getitem failed"))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn custom_reverse(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(support::int(42))
}
static SEQUENCE_METHODS: &[MethodDef] = &[
    MethodDef::method("__len__", NativeFn::NoArgs(seq_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(seq_getitem)),
];
static FAIL_SEQUENCE_METHODS: &[MethodDef] = &[
    MethodDef::method("__len__", NativeFn::NoArgs(seq_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(fail_getitem)),
];
static REVERSE_PROTOCOL_METHODS: &[MethodDef] = &[MethodDef::method(
    "__reversed__",
    NativeFn::NoArgs(custom_reverse),
)];
static NONE_REVERSE_METHODS: &[MethodDef] = &[
    MethodDef::none("__reversed__"),
    MethodDef::method("__len__", NativeFn::NoArgs(seq_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(seq_getitem)),
];

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn disabled_reverse(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}
static NONE_REVERSE_DESCRIPTOR_METHODS: &[MethodDef] = &[
    MethodDef::getter("__reversed__", disabled_reverse),
    MethodDef::method("__len__", NativeFn::NoArgs(seq_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(seq_getitem)),
];

fn reverse_source(rt: &mut Rt, methods: &'static [MethodDef]) -> Value {
    let ty = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "Sequence",
            module: "test",
            doc: None,
            layout: instance::layout(2),
            flags: TypeFlags::BASE_TYPE,
            methods,
        },
        &[],
    )
    .expect("sequence type");
    let value = instance::new(rt, ty).expect("sequence");
    fields(rt, value).set(rt, 0, support::int(4));
    fields(rt, value).set(rt, 1, support::int(-1));
    value
}

#[test]
fn reversed_protocol_and_fallback_hints_shrinking_and_errors() {
    let mut vm = start(Collection::Stress);
    let source = reverse_source(&mut vm.rt, REVERSE_PROTOCOL_METHODS);
    assert_eq!(make(&mut vm, "reversed", &[source], &[]), support::int(42));
    for methods in [NONE_REVERSE_METHODS, NONE_REVERSE_DESCRIPTOR_METHODS] {
        let source = reverse_source(&mut vm.rt, methods);
        let result = invoke(&mut vm, "reversed", &[source], &[]);
        error(
            &mut vm,
            result,
            "TypeError: 'test.Sequence' object is not reversible",
        );
    }
    let source = reverse_source(&mut vm.rt, SEQUENCE_METHODS);
    let reversed = make(&mut vm, "reversed", &[source], &[]);
    assert_eq!(
        container::iter(&mut vm.rt, reversed).expect("self iterator"),
        reversed
    );
    assert_eq!(
        method(&mut vm, reversed, "__length_hint__").expect("hint"),
        support::int(4)
    );
    assert_eq!(next_repr(&mut vm, reversed), "3");
    fields(&vm.rt, source).set(&vm.rt, 0, support::int(1));
    assert_eq!(
        method(&mut vm, reversed, "__length_hint__").expect("shrunken hint"),
        support::int(0)
    );
    // A short len alone does not prevent a successful __getitem__ at the old index.
    assert_eq!(next_repr(&mut vm, reversed), "2");
    fields(&vm.rt, source).set(&vm.rt, 1, support::int(1));
    assert!(
        container::next(&mut vm.rt, reversed)
            .expect("IndexError exhausts")
            .is_none()
    );
    fields(&vm.rt, source).set(&vm.rt, 0, support::int(100));
    fields(&vm.rt, source).set(&vm.rt, 1, support::int(-1));
    assert!(
        container::next(&mut vm.rt, reversed)
            .expect("sticky")
            .is_none()
    );
    assert_eq!(
        method(&mut vm, reversed, "__length_hint__").expect("done hint"),
        support::int(0)
    );
    let source = reverse_source(&mut vm.rt, FAIL_SEQUENCE_METHODS);
    let reversed = make(&mut vm, "reversed", &[source], &[]);
    let result = raw_next(&mut vm, reversed);
    error(&mut vm, result, "ValueError: getitem failed");
    assert!(
        container::next(&mut vm.rt, reversed)
            .expect("error also exhausts")
            .is_none()
    );
}

fn fresh_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let item = script_next(rt, this)?;
    list::from_slice(rt, &[item])
}
static FRESH_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(script_iter)),
    MethodDef::method("__next__", NativeFn::NoArgs(fresh_next)),
];
fn row_tuple(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    tuple::from_slice(rt, args)
}
static ROW: MethodDef = MethodDef::method(
    "row",
    NativeFn::Positional {
        min: 0,
        max: NativeFn::VARARGS,
        f: row_tuple,
    },
);

#[test]
fn wide_rows_root_fresh_heap_values_during_every_next_call() {
    let mut vm = start(Collection::Stress);
    let log = list::from_slice(&mut vm.rt, &[]).expect("events");
    let owners = list::from_slice(&mut vm.rt, &[]).expect("input roots");
    let owners_list = Gc::<list::List>::downcast(owners).expect("list");
    let items = sequence(&mut vm, &[1, 2]);
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "Fresh",
            module: "test",
            doc: None,
            layout: instance::layout(4),
            flags: TypeFlags::BASE_TYPE,
            methods: FRESH_METHODS,
        },
        &[],
    )
    .expect("fresh type");
    let mut arguments = Vec::new();
    for id in 0..12 {
        let input = instance::new(&mut vm.rt, ty).expect("fresh source");
        let state = fields(&vm.rt, input);
        state.set(&vm.rt, 0, items);
        state.set(&vm.rt, 1, support::int(0));
        state.set(&vm.rt, 2, log);
        state.set(&vm.rt, 3, support::int(id));
        list::append(&mut vm.rt, owners_list, input).expect("root source");
        arguments.push(input);
    }
    // `owners` keeps the input vector's references alive. Each yielded list is new,
    // and ONLY the implementation's row scratch roots it across subsequent calls.
    let zipped = make(&mut vm, "zip", &arguments, &[]);
    assert_eq!(
        next_repr(&mut vm, zipped),
        "([1], [1], [1], [1], [1], [1], [1], [1], [1], [1], [1], [1])"
    );
    let callable =
        objects::descr::new_native_function(&mut vm.rt, &ROW, Value::NONE).expect("row function");
    arguments.insert(0, callable);
    let mapped = make(&mut vm, "map", &arguments, &[]);
    assert_eq!(
        next_repr(&mut vm, mapped),
        "([2], [2], [2], [2], [2], [2], [2], [2], [2], [2], [2], [2])"
    );
    assert_eq!(list::len(owners_list), 12);
}

#[test]
fn reversed_length_hint_errors_leave_iteration_position_intact() {
    let mut vm = start(Collection::Stress);
    let source = reverse_source(&mut vm.rt, SEQUENCE_METHODS);
    let reversed = make(&mut vm, "reversed", &[source], &[]);
    fields(&vm.rt, source).set(&vm.rt, 0, support::int(-1));
    let result = method(&mut vm, reversed, "__length_hint__");
    error(&mut vm, result, "ValueError: __len__() should return >= 0");
    assert_eq!(next_repr(&mut vm, reversed), "3");
    fields(&vm.rt, source).set(&vm.rt, 0, Value::from_f64(1.5));
    let result = method(&mut vm, reversed, "__length_hint__");
    error(
        &mut vm,
        result,
        "TypeError: 'float' object cannot be interpreted as an integer",
    );
    assert_eq!(next_repr(&mut vm, reversed), "2");
    fields(&vm.rt, source).set(&vm.rt, 0, support::int(4));
    assert_eq!(
        method(&mut vm, reversed, "__length_hint__").expect("hint"),
        support::int(2)
    );
}

#[test]
fn builtin_iterators_are_real_subclassable_immutable_types() {
    let mut vm = start(Collection::Stress);
    for name in ["enumerate", "zip", "map", "filter", "reversed"] {
        let base = builtin(&mut vm, name);
        let base = Gc::<Type>::downcast(base).expect("real type");
        assert!(base.has_flags(TypeFlags::BASE_TYPE));
        assert!(base.has_flags(TypeFlags::IMMUTABLE));
        let class_name = intern::intern_static(&mut vm.rt, "Child").expect("child name");
        let base_value = base.value(&vm.rt);
        let bases = tuple::from_slice(&mut vm.rt, &[base_value]).expect("bases");
        let namespace = dict::new(&mut vm.rt).expect("namespace");
        let metatype = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
        let child = call::call(
            &mut vm.rt,
            metatype,
            &[class_name, bases, namespace],
            Value::NONE,
        )
        .expect("subclass");
        let source = reverse_source(&mut vm.rt, SEQUENCE_METHODS);
        let source_tuple = sequence(&mut vm, &[1, 2]);
        let int_type = vm.rt.ty(BuiltinType::Int).value(&vm.rt);
        let args: &[Value] = match name {
            "map" => &[int_type, source_tuple],
            "filter" => &[Value::NONE, source_tuple],
            "reversed" => &[source],
            _ => &[source_tuple],
        };
        let iterator =
            call::call(&mut vm.rt, child, args, Value::NONE).expect("subclass constructor");
        assert_eq!(vm.rt.type_of(iterator).value(&vm.rt), child);
        assert_eq!(
            container::iter(&mut vm.rt, iterator).expect("iter is self"),
            iterator
        );
        let _ = raw_next(&mut vm, iterator).expect("inherited next");
    }
}
