//! CPython 3.14.6 exception semantics across both drivers and collection at every allocation.

mod support;

use abi::{Ins, Op, Value};
use compiler::{CodeUnit, ExceptionEntry};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, attribute, attrs, call,
    descr, intern, repr, string, typeops,
};
use support::{
    MODES, config, describe, function_unit, int, make_function, start_vm as start, text,
};
use vm::call::call_python;
use vm::{VmThread, exc, traceback};

fn modes(mut test: impl FnMut(&mut VmThread)) {
    for (driver, step) in MODES {
        for stress in [false, true] {
            let mut vm = start(config(driver, step, stress));
            test(&mut vm);
            assert_eq!(vm.rt.th.depth, 0);
            assert!(!vm.rt.is_pending());
        }
    }
}

fn execute(vm: &mut VmThread, unit: &CodeUnit, args: &[Value]) -> PyResult<Value> {
    let function = make_function(vm, unit);
    let callable = function.value(&vm.rt);
    call_python(vm, callable, args, Value::NONE)
}

fn operation(vm: &mut VmThread, instruction: Ins, args: &[Value], output: u8) -> Value {
    let params = ["a", "b", "c"];
    let unit = function_unit(
        "operation",
        &params[..args.len()],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            instruction,
            Ins::ad(Op::RETURN, output, 0),
        ],
    );
    execute(vm, &unit, args).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
}

fn caught_operation(vm: &mut VmThread, instruction: Ins, args: &[Value], output: u8) -> Value {
    caught_returning(vm, instruction, args, output, 7)
}

fn caught_returning(
    vm: &mut VmThread,
    instruction: Ins,
    args: &[Value],
    output: u8,
    caught: u8,
) -> Value {
    let params = ["a", "b", "c"];
    let mut unit = function_unit(
        "caught",
        &params[..args.len()],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            instruction,
            Ins::ad(Op::RETURN, output, 0),
            Ins::ad(Op::RETURN, caught, 0),
        ],
    );
    unit.exceptions = vec![ExceptionEntry {
        start: 1,
        end: 2,
        target: 3,
        exc_dst: 7,
    }];
    execute(vm, &unit, args).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
}

fn class_value(vm: &VmThread, class: BuiltinType) -> Value {
    vm.rt.ty(class).value(&vm.rt)
}

fn exception(vm: &mut VmThread, class: BuiltinType, message: &str) -> Value {
    let message = string::from_str(&mut vm.rt, message).expect("message");
    let class = class_value(vm, class);
    call::call(&mut vm.rt, class, &[message], Value::NONE).expect("exception constructor")
}

fn group(vm: &mut VmThread, message: &str, children: &[Value]) -> Value {
    let children = list::from_slice(&mut vm.rt, children).expect("children");
    let class = class_value(vm, BuiltinType::BaseExceptionGroup);
    construct_group(vm, class, message, children)
}

fn construct_group(vm: &mut VmThread, class: Value, message: &str, children: Value) -> Value {
    let message = string::from_str(&mut vm.rt, message).expect("message");
    call::call(&mut vm.rt, class, &[message, children], Value::NONE).expect("group")
}

fn get(vm: &mut VmThread, value: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, value, name).expect("attribute")
}

fn set(vm: &mut VmThread, value: Value, name: &'static str, field: Value) {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attrs::generic_setattr(&mut vm.rt, value, name, Some(field)).expect("attribute store");
}

fn members(vm: &mut VmThread, value: Value) -> Gc<Tuple> {
    Gc::<Tuple>::downcast(get(vm, value, "exceptions")).expect("group members")
}

fn raise_caught(vm: &mut VmThread, value: Value) -> Value {
    caught_operation(vm, Ins::abc(Op::RAISE, 0, 0, 1), &[value], 0)
}

fn split(vm: &mut VmThread, value: Value, class: Value, output: u8) -> Value {
    let result = operation(
        vm,
        Ins::abc(Op::EXC_GROUP_SPLIT, 2, 0, 1),
        &[value, class],
        output,
    );
    vm.set_top_handled(Value::NONE);
    result
}

fn merge(vm: &mut VmThread, original: Value, raised: &[Value]) -> Value {
    let raised = list::from_slice(&mut vm.rt, raised).expect("raised list");
    operation(
        vm,
        Ins::abc(Op::EXC_GROUP_MERGE, 0, 0, 1),
        &[original, raised],
        0,
    )
}

fn heap_class(
    vm: &mut VmThread,
    name: &str,
    base: BuiltinType,
    methods: &[(&'static str, &'static MethodDef)],
) -> Value {
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let namespace_dict = Gc::<Dict>::exact(namespace).expect("dict");
    let module_key = intern::intern_static(&mut vm.rt, "__module__").expect("module key");
    let module = string::from_str(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace_dict, module_key, module).expect("module entry");
    let name = string::from_str(&mut vm.rt, name).expect("class name");
    let base = class_value(vm, base);
    let bases = tuple::from_slice(&mut vm.rt, &[base]).expect("bases");
    let metatype = vm.rt.ty(BuiltinType::Type);
    let class = typeops::call_type(&mut vm.rt, metatype, &[name, bases, namespace], Value::NONE)
        .expect("class");
    let ty = Gc::<Type>::downcast(class).expect("type");
    for &(name, definition) in methods {
        let descriptor = descr::from_method_def(&mut vm.rt, ty, definition).expect("descriptor");
        let name = intern::intern_static(&mut vm.rt, name).expect("method name");
        typeops::type_setattr(&mut vm.rt, ty, name, Some(descriptor)).expect("install method");
    }
    class
}

#[test]
fn explicit_raise_normalizes_classes_and_causes_without_shadowable_builtins() {
    modes(|vm| {
        let value = exception(vm, BuiltinType::ValueError, "value");
        let cause = exception(vm, BuiltinType::LookupError, "cause");
        let raised = caught_operation(vm, Ins::abc(Op::RAISE, 0, 1, 3), &[value, cause], 0);
        assert_eq!(raised, value);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, value, Name::Cause).expect("cause"),
            cause
        );
        assert_eq!(
            traceback::exception_field(&mut vm.rt, value, Name::SuppressContext)
                .expect("suppression"),
            Value::TRUE
        );
        let value_class = class_value(vm, BuiltinType::ValueError);
        let cause_class = class_value(vm, BuiltinType::TypeError);
        let raised = caught_operation(
            vm,
            Ins::abc(Op::RAISE, 0, 1, 3),
            &[value_class, cause_class],
            0,
        );
        assert_eq!(vm.rt.type_name(raised).to_string(), "ValueError");
        let cause = traceback::exception_field(&mut vm.rt, raised, Name::Cause).expect("cause");
        assert_eq!(vm.rt.type_name(cause).to_string(), "TypeError");
        let raised = caught_operation(vm, Ins::abc(Op::RAISE, 0, 1, 3), &[value, Value::NONE], 0);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, raised, Name::Cause).expect("cause"),
            Value::NONE
        );
        assert_eq!(
            traceback::exception_field(&mut vm.rt, raised, Name::SuppressContext)
                .expect("suppression"),
            Value::TRUE
        );
    });
}

#[test]
fn invalid_raise_operands_have_cpython_messages() {
    modes(|vm| {
        let error = raise_caught(vm, int(42));
        assert_eq!(
            describe(vm, error),
            "TypeError: exceptions must derive from BaseException"
        );
        let value = exception(vm, BuiltinType::ValueError, "v");
        let error = caught_operation(vm, Ins::abc(Op::RAISE, 0, 1, 3), &[value, int(42)], 0);
        assert_eq!(
            describe(vm, error),
            "TypeError: exception causes must derive from BaseException"
        );
        let error = caught_operation(vm, Ins::abc(Op::RAISE, 0, 0, 0), &[], 0);
        assert_eq!(
            describe(vm, error),
            "RuntimeError: No active exception to reraise"
        );
    });
}

#[test]
fn bare_raise_and_reraise_keep_the_original_traceback() {
    modes(|vm| {
        let value = exception(vm, BuiltinType::ValueError, "v");
        let value = raise_caught(vm, value);
        let original =
            traceback::exception_field(&mut vm.rt, value, Name::Traceback).expect("traceback");
        vm.set_top_handled(value);
        let reraised = caught_operation(vm, Ins::abc(Op::RAISE, 0, 0, 0), &[], 0);
        assert_eq!(reraised, value);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, value, Name::Traceback).expect("traceback"),
            original
        );
        vm.set_top_handled(Value::NONE);
        let reraised = caught_operation(vm, Ins::ad(Op::RERAISE, 0, 0), &[value], 0);
        assert_eq!(reraised, value);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, value, Name::Traceback).expect("traceback"),
            original
        );
    });
}

#[test]
fn handled_exception_entry_handles_aliasing_and_restores_the_exact_previous_entry() {
    modes(|vm| {
        let previous = exception(vm, BuiltinType::KeyError, "old");
        let current = exception(vm, BuiltinType::ValueError, "new");
        vm.set_top_handled(previous);
        let saved = operation(vm, Ins::ad(Op::EXC_ENTER, 0, 0), &[current], 0);
        assert_eq!(saved, previous);
        assert_eq!(vm.top_handled(), current);
        operation(vm, Ins::ad(Op::EXC_LEAVE, 0, 0), &[saved], 0);
        assert_eq!(vm.top_handled(), previous);
        vm.set_top_handled(Value::NONE);
    });
}

#[test]
fn except_matching_validates_every_flat_tuple_member_before_testing_any_match() {
    modes(|vm| {
        let error = exception(vm, BuiltinType::ValueError, "v");
        let value_class = class_value(vm, BuiltinType::ValueError);
        let base_class = class_value(vm, BuiltinType::Exception);
        assert!(exc::exception_matches(vm, error, base_class).expect("subclass match"));
        let classes = tuple::from_slice(&mut vm.rt, &[base_class, value_class]).expect("classes");
        assert_eq!(
            operation(vm, Ins::abc(Op::EXC_MATCH, 1, 0, 1), &[error, classes], 1),
            Value::TRUE
        );
        for invalid in [int(42), classes] {
            let target =
                tuple::from_slice(&mut vm.rt, &[value_class, invalid]).expect("invalid target");
            let invalid =
                caught_operation(vm, Ins::abc(Op::EXC_MATCH, 1, 0, 1), &[error, target], 1);
            assert_eq!(
                describe(vm, invalid),
                "TypeError: catching classes that do not inherit from BaseException is not allowed"
            );
        }
        let empty = vm.rt.shared().consts.empty_tuple;
        assert_eq!(
            operation(vm, Ins::abc(Op::EXC_MATCH, 1, 0, 1), &[error, empty], 1),
            Value::FALSE
        );
    });
}

#[test]
fn assertion_opcodes_distinguish_absent_message_from_none() {
    modes(|vm| {
        let absent = caught_operation(vm, Ins::ad(Op::ASSERT_FAIL, 0, 1), &[], 0);
        let args = get(vm, absent, "args");
        assert_eq!(tuple::len(Gc::<Tuple>::downcast(args).expect("args")), 0);
        let explicit = caught_operation(vm, Ins::ad(Op::ASSERT_FAIL, 0, 0), &[Value::NONE], 0);
        let args = get(vm, explicit, "args");
        let args = Gc::<Tuple>::downcast(args).expect("args");
        assert_eq!(tuple::len(args), 1);
        assert_eq!(tuple::item(args, 0), Value::NONE);
        assert_eq!(describe(vm, explicit), "AssertionError: None");
    });
}

#[test]
fn except_star_wraps_individual_errors_and_preserves_split_leaf_identity() {
    modes(|vm| {
        let value = exception(vm, BuiltinType::ValueError, "v");
        let other = exception(vm, BuiltinType::TypeError, "t");
        let class = class_value(vm, BuiltinType::ValueError);
        let wrapped = split(vm, value, class, 2);
        assert_eq!(vm.rt.type_name(wrapped).to_string(), "ExceptionGroup");
        assert_eq!(text(get(vm, wrapped, "message")), "");
        assert_eq!(tuple::item(members(vm, wrapped), 0), value);
        let wrapper_traceback = traceback::exception_field(&mut vm.rt, wrapped, Name::Traceback)
            .expect("wrapper traceback");
        assert!(!wrapper_traceback.is_none());
        assert_eq!(get(vm, wrapper_traceback, "tb_lineno"), int(1));
        assert_eq!(merge(vm, value, &[wrapped, Value::NONE]), wrapped);
        let original = group(vm, "g", &[value, other]);
        let original = raise_caught(vm, original);
        let matched = split(vm, original, class, 2);
        let rest = split(vm, original, class, 3);
        assert_eq!(tuple::item(members(vm, matched), 0), value);
        assert_eq!(tuple::item(members(vm, rest), 0), other);
        let projected = merge(vm, original, &[matched, rest, Value::NONE]);
        assert_ne!(projected, original);
        let projected_members = members(vm, projected);
        assert_eq!(tuple::len(projected_members), 2);
        assert_eq!(tuple::item(projected_members, 0), value);
        assert_eq!(tuple::item(projected_members, 1), other);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, projected, Name::Traceback).expect("traceback"),
            traceback::exception_field(&mut vm.rt, original, Name::Traceback).expect("traceback")
        );
    });
}

#[test]
fn split_supports_the_compiler_rest_in_place_window_and_base_exception_wrapping() {
    modes(|vm| {
        let value = exception(vm, BuiltinType::ValueError, "v");
        let other = exception(vm, BuiltinType::TypeError, "t");
        let original = group(vm, "g", &[value, other]);
        let target = class_value(vm, BuiltinType::ValueError);
        let matched = operation(
            vm,
            Ins::abc(Op::EXC_GROUP_SPLIT, 0, 1, 2),
            &[Value::NONE, original, target],
            0,
        );
        assert_eq!(tuple::item(members(vm, matched), 0), value);
        assert_eq!(vm.top_handled(), matched);
        vm.set_top_handled(Value::NONE);
        let rest = operation(
            vm,
            Ins::abc(Op::EXC_GROUP_SPLIT, 0, 1, 2),
            &[Value::NONE, original, target],
            1,
        );
        assert_eq!(tuple::item(members(vm, rest), 0), other);
        vm.set_top_handled(Value::NONE);
        let interrupt = exception(vm, BuiltinType::KeyboardInterrupt, "interrupt");
        let target = class_value(vm, BuiltinType::BaseException);
        let wrapped = split(vm, interrupt, target, 2);
        assert_eq!(vm.rt.type_name(wrapped).to_string(), "BaseExceptionGroup");
        assert_eq!(tuple::item(members(vm, wrapped), 0), interrupt);
    });
}

#[test]
fn star_merging_rebuilds_the_original_tree_and_keeps_new_errors_first() {
    modes(|vm| {
        let v = exception(vm, BuiltinType::ValueError, "v");
        let t = exception(vm, BuiltinType::TypeError, "t");
        let k = exception(vm, BuiltinType::KeyError, "k");
        let child = group(vm, "child", &[v, t]);
        let original = group(vm, "root", &[child, k]);
        let original = raise_caught(vm, original);
        let value_class = class_value(vm, BuiltinType::ValueError);
        let remainder = split(vm, original, value_class, 3);
        let fresh = exception(vm, BuiltinType::RuntimeError, "new");
        let merged = merge(vm, original, &[fresh, remainder]);
        assert_eq!(text(get(vm, merged, "message")), "");
        let outer = members(vm, merged);
        assert_eq!(tuple::len(outer), 2);
        assert_eq!(tuple::item(outer, 0), fresh);
        let root = tuple::item(outer, 1);
        assert_eq!(text(get(vm, root, "message")), "root");
        let root_children = members(vm, root);
        assert_eq!(tuple::item(root_children, 1), k);
        let child = tuple::item(root_children, 0);
        assert_eq!(text(get(vm, child, "message")), "child");
        let children = members(vm, child);
        assert_eq!(tuple::len(children), 1);
        assert_eq!(tuple::item(children, 0), t);
        assert_eq!(merge(vm, original, &[fresh]), fresh);
        assert_eq!(merge(vm, original, &[Value::NONE]), Value::NONE);
    });
}

#[test]
fn changing_cause_marks_an_except_star_part_as_newly_raised() {
    modes(|vm| {
        let v = exception(vm, BuiltinType::ValueError, "v");
        let t = exception(vm, BuiltinType::TypeError, "t");
        let original = group(vm, "g", &[v, t]);
        let original = raise_caught(vm, original);
        let class = class_value(vm, BuiltinType::ValueError);
        let matched = split(vm, original, class, 2);
        let rest = split(vm, original, class, 3);
        let cause = exception(vm, BuiltinType::RuntimeError, "new cause");
        traceback::set_exception_field(&mut vm.rt, matched, Name::Cause, cause)
            .expect("cause change");
        let merged = merge(vm, original, &[matched, rest]);
        let children = members(vm, merged);
        assert_eq!(tuple::item(children, 0), matched);
        assert_eq!(tuple::item(members(vm, tuple::item(children, 1)), 0), t);
    });
}

#[test]
fn star_target_validation_precedes_splitting_even_for_none_and_whole_matches() {
    modes(|vm| {
        let value = exception(vm, BuiltinType::ValueError, "v");
        for class in [BuiltinType::BaseExceptionGroup, BuiltinType::ExceptionGroup] {
            let class = class_value(vm, class);
            let error = caught_operation(
                vm,
                Ins::abc(Op::EXC_GROUP_SPLIT, 2, 0, 1),
                &[value, class],
                2,
            );
            assert_eq!(
                describe(vm, error),
                "TypeError: catching ExceptionGroup with except* is not allowed. Use except instead."
            );
            let invalid = tuple::from_slice(&mut vm.rt, &[class, int(42)]).expect("invalid tuple");
            let error = caught_operation(
                vm,
                Ins::abc(Op::EXC_GROUP_SPLIT, 2, 0, 1),
                &[Value::NONE, invalid],
                2,
            );
            assert_eq!(
                describe(vm, error),
                "TypeError: catching classes that do not inherit from BaseException is not allowed"
            );
        }
    });
}

fn log(rt: &mut Rt, receiver: Value, marker: i64) -> PyResult<Gc<List>> {
    let key = intern::intern_static(rt, "log")?;
    let value = attrs::generic_getattr(rt, receiver, key)?.expect("test log");
    let list = Gc::<List>::downcast(value).expect("log list");
    list::append(rt, list, int(marker))?;
    Ok(list)
}

fn context_enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 1)?;
    Ok(int(42))
}

fn context_exit(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let log = log(rt, this, 2)?;
    for &arg in args {
        list::append(rt, log, arg)?;
    }
    Ok(Value::TRUE)
}

fn forbidden_attribute(rt: &mut Rt, _this: Value, _name: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::RuntimeError, "instance lookup must not run"))
}

static ENTER: MethodDef = MethodDef::method("__enter__", NativeFn::NoArgs(context_enter));
static EXIT: MethodDef = MethodDef::method(
    "__exit__",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: context_exit,
    },
);
static GETATTRIBUTE: MethodDef =
    MethodDef::method("__getattribute__", NativeFn::OneArg(forbidden_attribute));

#[test]
fn with_protocol_uses_type_lookup_and_exit_receives_the_original_exception_and_traceback() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "Manager",
            BuiltinType::Object,
            &[
                ("__enter__", &ENTER),
                ("__exit__", &EXIT),
                ("__getattribute__", &GETATTRIBUTE),
            ],
        );
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        let recorded = list::from_slice(&mut vm.rt, &[]).expect("log");
        set(vm, manager, "log", recorded);
        let recorded = Gc::<List>::exact(recorded).expect("log");
        let exit = operation(vm, Ins::ad(Op::WITH_ENTER, 1, 0), &[manager], 1);
        assert_eq!(list::item_at(recorded, 0), Some(int(1)));
        assert_eq!(
            operation(
                vm,
                Ins::abc(Op::WITH_EXIT, 2, 0, 1),
                &[exit, Value::NONE],
                2
            ),
            Value::TRUE
        );
        for index in 2..5 {
            assert_eq!(list::item_at(recorded, index), Some(Value::NONE));
        }
        let error = exception(vm, BuiltinType::ValueError, "v");
        let error = raise_caught(vm, error);
        let expected_traceback =
            traceback::exception_field(&mut vm.rt, error, Name::Traceback).expect("traceback");
        assert_eq!(
            operation(vm, Ins::abc(Op::WITH_EXIT, 0, 0, 1), &[exit, error], 0),
            Value::TRUE
        );
        assert_eq!(
            list::item_at(recorded, 6),
            Some(class_value(vm, BuiltinType::ValueError))
        );
        assert_eq!(list::item_at(recorded, 7), Some(error));
        assert_eq!(list::item_at(recorded, 8), Some(expected_traceback));
    });
}

#[test]
fn with_enter_pair_can_alias_its_manager_and_missing_methods_have_exact_messages() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "Manager",
            BuiltinType::Object,
            &[("__enter__", &ENTER), ("__exit__", &EXIT)],
        );
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        let recorded = list::from_slice(&mut vm.rt, &[]).expect("log");
        set(vm, manager, "log", recorded);
        assert_eq!(
            operation(vm, Ins::ad(Op::WITH_ENTER, 0, 0), &[manager], 1),
            int(42)
        );
        assert_eq!(
            operation(
                vm,
                Ins::ad(Op::WITH_ENTER, 0, 1),
                &[Value::NONE, manager],
                1
            ),
            int(42)
        );
        let error = caught_operation(vm, Ins::ad(Op::WITH_ENTER, 1, 0), &[int(1)], 1);
        assert_eq!(
            describe(vm, error),
            "TypeError: 'int' object does not support the context manager protocol (missed __exit__ method)"
        );
        let class = heap_class(vm, "ExitOnly", BuiltinType::Object, &[("__exit__", &EXIT)]);
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        let error = caught_operation(vm, Ins::ad(Op::WITH_ENTER, 1, 0), &[manager], 1);
        assert_eq!(
            describe(vm, error),
            "TypeError: 'ExitOnly' object does not support the context manager protocol (missed __enter__ method)"
        );
    });
}

fn bound_enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 13)?;
    Ok(int(42))
}

fn bound_exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    log(rt, this, 14)?;
    Ok(int(17))
}

static BOUND_ENTER: MethodDef = MethodDef::method("__enter__", NativeFn::NoArgs(bound_enter));
static BOUND_EXIT: MethodDef = MethodDef::method(
    "__exit__",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: bound_exit,
    },
);

fn lookup_enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 12)?;
    descr::new_native_function(rt, &BOUND_ENTER, this)
}

fn lookup_exit(rt: &mut Rt, this: Value) -> PyResult<Value> {
    log(rt, this, 11)?;
    descr::new_native_function(rt, &BOUND_EXIT, this)
}

fn failing_exit_lookup(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::AttributeError, "descriptor missing"))
}

static ENTER_GETTER: MethodDef = MethodDef::getter("__enter__", lookup_enter);
static EXIT_GETTER: MethodDef = MethodDef::getter("__exit__", lookup_exit);
static FAILING_EXIT_GETTER: MethodDef = MethodDef::getter("__exit__", failing_exit_lookup);

#[test]
fn context_lookup_binds_exit_before_enter_and_propagates_descriptor_errors() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "Descriptors",
            BuiltinType::Object,
            &[("__enter__", &ENTER_GETTER), ("__exit__", &EXIT_GETTER)],
        );
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        let recorded = list::from_slice(&mut vm.rt, &[]).expect("log");
        set(vm, manager, "log", recorded);
        let exit = operation(vm, Ins::ad(Op::WITH_ENTER, 1, 0), &[manager], 1);
        assert_eq!(
            operation(
                vm,
                Ins::abc(Op::WITH_EXIT, 2, 0, 1),
                &[exit, Value::NONE],
                2
            ),
            int(17)
        );
        let recorded = Gc::<List>::exact(recorded).expect("log");
        assert_eq!(list::len(recorded), 4);
        for (index, marker) in [11, 12, 13, 14].into_iter().enumerate() {
            assert_eq!(list::item_at(recorded, index), Some(int(marker)));
        }
        let class = heap_class(
            vm,
            "BadDescriptor",
            BuiltinType::Object,
            &[
                ("__enter__", &ENTER_GETTER),
                ("__exit__", &FAILING_EXIT_GETTER),
            ],
        );
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        let error = caught_operation(vm, Ins::ad(Op::WITH_ENTER, 1, 0), &[manager], 1);
        assert_eq!(describe(vm, error), "AttributeError: descriptor missing");
    });
}

fn split_override(rt: &mut Rt, this: Value, _class: Value) -> PyResult<Value> {
    let key = intern::intern_static(rt, "reply")?;
    attribute::getattr(rt, this, key)
}

static SPLIT_OVERRIDE: MethodDef = MethodDef::method("split", NativeFn::OneArg(split_override));

#[test]
fn custom_group_split_is_used_only_for_partial_matches_and_validates_its_result() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "G",
            BuiltinType::ExceptionGroup,
            &[("split", &SPLIT_OVERRIDE)],
        );
        let child = exception(vm, BuiltinType::ValueError, "v");
        let children = list::from_slice(&mut vm.rt, &[child]).expect("children");
        let original = construct_group(vm, class, "g", children);
        let whole = class_value(vm, BuiltinType::Exception);
        assert_eq!(split(vm, original, whole, 2), original);
        let value_class = class_value(vm, BuiltinType::ValueError);
        set(vm, original, "reply", Value::NONE);
        let error = caught_operation(
            vm,
            Ins::abc(Op::EXC_GROUP_SPLIT, 2, 0, 1),
            &[original, value_class],
            2,
        );
        assert_eq!(
            describe(vm, error),
            "TypeError: G.split must return a tuple, not NoneType"
        );
        let short = tuple::from_slice(&mut vm.rt, &[Value::NONE]).expect("short tuple");
        set(vm, original, "reply", short);
        let error = caught_operation(
            vm,
            Ins::abc(Op::EXC_GROUP_SPLIT, 2, 0, 1),
            &[original, value_class],
            2,
        );
        assert_eq!(
            describe(vm, error),
            "TypeError: G.split must return a 2-tuple, got tuple of size 1"
        );
        let reply =
            tuple::from_slice(&mut vm.rt, &[Value::NONE, original, int(99)]).expect("long tuple");
        set(vm, original, "reply", reply);
        assert_eq!(split(vm, original, value_class, 3), original);
    });
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "NativeFn constructors must return PyResult"
)]
const fn bad_exception_new(
    _rt: &mut Rt,
    _class: Value,
    _args: &[Value],
    _keywords: Value,
) -> PyResult<Value> {
    Ok(int(42))
}

static BAD_NEW: MethodDef = MethodDef::new(NativeFn::Keywords(bad_exception_new));

#[test]
fn exception_constructor_must_return_an_exception_instance() {
    modes(|vm| {
        let class = heap_class(vm, "Bad", BuiltinType::Exception, &[("__new__", &BAD_NEW)]);
        let error = raise_caught(vm, class);
        assert_eq!(
            describe(vm, error),
            "TypeError: calling <class '__main__.Bad'> should have returned an instance of BaseException, not <class 'int'>"
        );
    });
}

fn foreign_exception_new(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    _keywords: Value,
) -> PyResult<Value> {
    let calls_key = intern::intern_static(rt, "calls")?;
    let calls = attribute::getattr(rt, class, calls_key)?;
    list::append(
        rt,
        Gc::<List>::exact(calls).expect("calls list"),
        int(args.len() as i64),
    )?;
    let key = intern::intern_static(rt, if args.is_empty() { "first" } else { "second" })?;
    attribute::getattr(rt, class, key)
}

static FOREIGN_NEW: MethodDef = MethodDef::new(NativeFn::Keywords(foreign_exception_new));

fn set_class(vm: &mut VmThread, class: Value, name: &'static str, value: Value) {
    let class = Gc::<Type>::downcast(class).expect("class");
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    typeops::type_setattr(&mut vm.rt, class, name, Some(value)).expect("class attribute");
}

#[test]
fn foreign_exceptions_from_new_are_normalized_again_only_for_the_raised_class() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "Foreign",
            BuiltinType::Exception,
            &[("__new__", &FOREIGN_NEW)],
        );
        let first = exception(vm, BuiltinType::ValueError, "first");
        let second = exception(vm, BuiltinType::RuntimeError, "second");
        let calls = list::from_slice(&mut vm.rt, &[]).expect("calls");
        set_class(vm, class, "calls", calls);
        set_class(vm, class, "first", first);
        set_class(vm, class, "second", second);
        assert_eq!(raise_caught(vm, class), second);
        let calls = Gc::<List>::exact(calls).expect("calls");
        assert_eq!(list::len(calls), 2);
        assert_eq!(list::item_at(calls, 0), Some(int(0)));
        assert_eq!(list::item_at(calls, 1), Some(int(1)));
        let cause_calls = list::from_slice(&mut vm.rt, &[]).expect("calls");
        set_class(vm, class, "calls", cause_calls);
        let value = exception(vm, BuiltinType::LookupError, "outer");
        let raised = caught_operation(vm, Ins::abc(Op::RAISE, 0, 1, 3), &[value, class], 0);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, raised, Name::Cause).expect("cause"),
            first
        );
        assert_eq!(list::len(Gc::<List>::exact(cause_calls).expect("calls")), 1);
        set_class(vm, class, "second", int(42));
        let error = raise_caught(vm, class);
        assert_eq!(
            describe(vm, error),
            "TypeError: calling <class '__main__.Foreign'> should have returned an instance of BaseException, not int"
        );
    });
}

#[test]
fn foreign_exception_second_normalization_occurs_after_cause_assignment() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "Foreign",
            BuiltinType::Exception,
            &[("__new__", &FOREIGN_NEW)],
        );
        let cause_class = heap_class(
            vm,
            "Cause",
            BuiltinType::Exception,
            &[("__new__", &FOREIGN_NEW)],
        );
        let first = exception(vm, BuiltinType::ValueError, "first");
        let second = exception(vm, BuiltinType::RuntimeError, "second");
        let cause = exception(vm, BuiltinType::KeyError, "cause");
        let calls = list::from_slice(&mut vm.rt, &[]).expect("calls");
        for target in [class, cause_class] {
            set_class(vm, target, "calls", calls);
        }
        set_class(vm, class, "first", first);
        set_class(vm, class, "second", second);
        set_class(vm, cause_class, "first", cause);
        let raised = caught_operation(vm, Ins::abc(Op::RAISE, 0, 1, 3), &[class, cause_class], 0);
        assert_eq!(raised, second);
        assert_eq!(
            traceback::exception_field(&mut vm.rt, second, Name::Cause).expect("final cause"),
            Value::NONE
        );
        assert_eq!(
            traceback::exception_field(&mut vm.rt, first, Name::Cause).expect("initial cause"),
            cause
        );
        let calls = Gc::<List>::exact(calls).expect("calls");
        assert_eq!(list::len(calls), 3);
        for (index, count) in [0, 0, 1].into_iter().enumerate() {
            assert_eq!(list::item_at(calls, index), Some(int(count)));
        }
    });
}

fn custom_derive(rt: &mut Rt, this: Value, children: Value) -> PyResult<Value> {
    log(rt, this, 4)?;
    let key = intern::intern_static(rt, "message")?;
    let message = attribute::getattr(rt, this, key)?;
    let class = rt.type_of(this).value(rt);
    call::call(rt, class, &[message, children], Value::NONE)
}

fn forbidden_subgroup(rt: &mut Rt, _this: Value, _matcher: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::RuntimeError,
        "overridden subgroup must not run during merge",
    ))
}

static DERIVE: MethodDef = MethodDef::method("derive", NativeFn::OneArg(custom_derive));
static SUBGROUP: MethodDef = MethodDef::method("subgroup", NativeFn::OneArg(forbidden_subgroup));

#[test]
fn star_projection_uses_custom_derive_but_not_an_overridden_subgroup_method() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "G",
            BuiltinType::ExceptionGroup,
            &[("derive", &DERIVE), ("subgroup", &SUBGROUP)],
        );
        let value = exception(vm, BuiltinType::ValueError, "v");
        let other = exception(vm, BuiltinType::TypeError, "t");
        let children = list::from_slice(&mut vm.rt, &[value, other]).expect("children");
        let original = construct_group(vm, class, "g", children);
        let recorded = list::from_slice(&mut vm.rt, &[]).expect("log");
        set(vm, original, "log", recorded);
        let original = raise_caught(vm, original);
        let target = class_value(vm, BuiltinType::ValueError);
        let rest = split(vm, original, target, 3);
        let recorded = Gc::<List>::exact(recorded).expect("log");
        let before = list::len(recorded);
        let result = merge(vm, original, &[rest]);
        assert_eq!(vm.rt.type_name(result).to_string(), "G");
        assert_eq!(tuple::item(members(vm, result), 0), other);
        assert_eq!(list::len(recorded), before + 1);
    });
}

fn failing_enter(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "enter failed"))
}

static FAILING_ENTER: MethodDef = MethodDef::method("__enter__", NativeFn::NoArgs(failing_enter));

#[test]
fn failed_pair_operations_do_not_overwrite_either_destination_or_handled_exception() {
    modes(|vm| {
        let class = heap_class(
            vm,
            "Failing",
            BuiltinType::Object,
            &[("__enter__", &FAILING_ENTER), ("__exit__", &EXIT)],
        );
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        for output in [0, 1] {
            let actual = caught_returning(
                vm,
                Ins::ad(Op::WITH_ENTER, 0, 0),
                &[manager, int(99)],
                output,
                output,
            );
            assert_eq!(actual, if output == 0 { manager } else { int(99) });
        }
        let child = exception(vm, BuiltinType::ValueError, "v");
        let original = group(vm, "g", &[child]);
        for output in [0, 1] {
            let actual = caught_returning(
                vm,
                Ins::abc(Op::EXC_GROUP_SPLIT, 0, 0, 2),
                &[original, int(99), int(42)],
                output,
                output,
            );
            assert_eq!(actual, if output == 0 { original } else { int(99) });
            assert_eq!(vm.top_handled(), Value::NONE);
        }
    });
}

fn compiled_f(source: &str) -> CodeUnit {
    let mut vm = support::start_vm(support::config(vm::Driver::Match, false, true));
    let mut module = vm::source::compile(
        &mut vm,
        source.as_bytes(),
        "<exceptions>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile source: {}", support::describe_pending(&mut vm)));
    let index = module
        .children
        .iter()
        .position(|unit| &*unit.name == "f")
        .expect("function f");
    module.children.remove(index)
}

#[test]
fn compiled_nested_handlers_and_with_cleanup_restore_handled_state() {
    // These sources use only foundation and package-D opcodes; their def is loaded
    // directly, so no MAKE_FUNCTION, globals, or Python builtins are required.
    let caught = compiled_f("def f(m,e):\n with m:\n  try:\n   raise e\n  except:\n   return e\n");
    let replacement = compiled_f(
        "def f(m,e,replacement):\n with m:\n  try:\n   return e\n  finally:\n   raise replacement\n",
    );
    modes(|vm| {
        let class = heap_class(
            vm,
            "Manager",
            BuiltinType::Object,
            &[("__enter__", &ENTER), ("__exit__", &EXIT)],
        );
        let manager = call::call(&mut vm.rt, class, &[], Value::NONE).expect("manager");
        let recorded = list::from_slice(&mut vm.rt, &[]).expect("log");
        set(vm, manager, "log", recorded);
        let first = exception(vm, BuiltinType::ValueError, "first");
        assert_eq!(
            execute(vm, &caught, &[manager, first]).expect("caught return"),
            first
        );
        assert_eq!(vm.top_handled(), Value::NONE);
        let second = exception(vm, BuiltinType::RuntimeError, "replacement");
        assert_eq!(
            execute(vm, &replacement, &[manager, first, second])
                .expect("exit suppresses replacement"),
            Value::NONE
        );
        assert_eq!(vm.top_handled(), Value::NONE);
        let recorded = Gc::<List>::exact(recorded).expect("log");
        assert_eq!(list::item_at(recorded, 6), Some(int(2)));
        assert_eq!(
            list::item_at(recorded, 7),
            Some(class_value(vm, BuiltinType::RuntimeError))
        );
        assert_eq!(list::item_at(recorded, 8), Some(second));
    });
}

#[test]
fn rendered_cause_and_context_chains_match_recorded_oracle_text_without_a_traceback() {
    modes(|vm| {
        let first = exception(vm, BuiltinType::ValueError, "first");
        let second = exception(vm, BuiltinType::RuntimeError, "second");
        traceback::set_exception_field(&mut vm.rt, second, Name::Cause, first).expect("cause");
        assert_eq!(
            traceback::format_exception(vm, second),
            "ValueError: first\n\nThe above exception was the direct cause of the following exception:\n\nRuntimeError: second\n"
        );
        traceback::set_exception_field(&mut vm.rt, second, Name::Cause, Value::NONE)
            .expect("clear cause");
        traceback::set_exception_field(&mut vm.rt, second, Name::SuppressContext, Value::FALSE)
            .expect("context visible");
        traceback::set_exception_field(&mut vm.rt, second, Name::Context, first).expect("context");
        assert_eq!(
            traceback::format_exception(vm, second),
            "ValueError: first\n\nDuring handling of the above exception, another exception occurred:\n\nRuntimeError: second\n"
        );
        let note = string::from_str(&mut vm.rt, "note\ncontinued").expect("note");
        let key = intern::intern_static(&mut vm.rt, "add_note").expect("name");
        let method = attribute::getattr(&mut vm.rt, second, key).expect("add_note");
        call::call(&mut vm.rt, method, &[note], Value::NONE).expect("note recorded");
        assert!(
            traceback::format_exception(vm, second)
                .ends_with("RuntimeError: second\nnote\ncontinued\n")
        );
        let rendered = repr::to_str(&mut vm.rt, second).expect("str");
        assert_eq!(text(rendered), "second");
    });
}
