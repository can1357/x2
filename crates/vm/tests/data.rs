//! Data-handler semantics against CPython 3.14.6, without depending on other handler packages.

mod support;

use abi::{BranchSense, CmpFlags, CmpOp, CommonConst, Ins, Op, Value};
use compiler::opflags::{CONVERSION_ASCII, CONVERSION_REPR, CONVERSION_STR, FORMAT_HAS_SPEC};
use compiler::{CellDesc, CellSource, CodeUnit, Constant, ExceptionEntry, Int, NameIdx};
use objects::dict::{self, Dict};
use objects::list;
use objects::tuple;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, call as object_call,
    container, descr, int, string, typeops,
};
use vm::function::FunctionField;
use vm::{VmThread, cell};

fn invoke(vm: &mut VmThread, unit: &CodeUnit, args: &[Value]) -> Result<Value, String> {
    let function = support::make_function(vm, unit);
    support::invoke(vm, function, args, &[])
}

fn binary_unit(op: Op) -> CodeUnit {
    support::function_unit(
        "binary",
        &["x", "y"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(op, 0, 0, 1),
            Ins::ad(Op::RETURN, 0, 0),
        ],
    )
}

fn unary_unit(op: Op) -> CodeUnit {
    support::function_unit(
        "unary",
        &["x"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(op, 0, 0),
            Ins::ad(Op::RETURN, 0, 0),
        ],
    )
}

fn branch_unit(op: CmpOp, sense: BranchSense) -> CodeUnit {
    let flags = CmpFlags::new(op, sense).to_u8();
    support::function_unit(
        "branch",
        &["x", "y"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::BR_CMP_VV, 0, 1, flags),
            Ins::from_bits(2),
            Ins::ad(Op::LOAD_BOOL, 2, 0),
            Ins::ad(Op::RETURN, 2, 0),
            Ins::ad(Op::LOAD_BOOL, 2, 1),
            Ins::ad(Op::RETURN, 2, 0),
        ],
    )
}

fn rich_unit(op: Op) -> CodeUnit {
    binary_unit(op)
}

#[test]
fn unit_step_specialization_requires_exact_one_and_preserves_python_arithmetic() {
    let mut vm = support::start_vm(support::config(vm::Driver::Threaded, false, false));
    for (op, byte, limit, bool_result) in [
        (Op::IADDVK, Op::IADDVK_ONE, Value::INT_MAX, 2),
        (Op::ISUBVK, Op::ISUBVK_ONE, Value::INT_MIN, 0),
    ] {
        let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
        words.extend(Ins::wide_abc(op, 0, 0, 256));
        words.push(Ins::ad(Op::RETURN, 0, 0));
        let mut unit = support::function_unit("step", &["x"], words);
        unit.consts = vec![Constant::Bool(false); 257];
        unit.consts[256] = Constant::Int(Int::Small(1));
        let function = support::make_function(&mut vm, &unit);
        assert_eq!(support::invoke(&mut vm, function, &[Value::TRUE], &[]), Ok(support::int(bool_result)));
        let overflow = support::invoke(&mut vm, function, &[support::int(limit)], &[]).unwrap();
        assert!(overflow.is_bigint());
        assert_eq!(function.code().execution_op(2), Some(byte));
        assert_eq!(function.code().canon()[2].op(), Some(op));
        unit.consts[256] = Constant::Bool(true);
        let function = support::make_function(&mut vm, &unit);
        assert_eq!(support::invoke(&mut vm, function, &[Value::TRUE], &[]), Ok(support::int(bool_result)));
        assert_eq!(function.code().execution_op(2), Some(op));
    }
}

#[test]
fn every_arithmetic_form_keeps_operand_order_and_python_integer_semantics() {
    let operations = [
        (
            [Op::ADDVV, Op::ADDVK, Op::ADDKV, Op::IADDVV, Op::IADDVK],
            "-4",
        ),
        (
            [Op::SUBVV, Op::SUBVK, Op::SUBKV, Op::ISUBVV, Op::ISUBVK],
            "-10",
        ),
        (
            [Op::MULVV, Op::MULVK, Op::MULKV, Op::IMULVV, Op::IMULVK],
            "-21",
        ),
        (
            [
                Op::TRUEDIVVV,
                Op::TRUEDIVVK,
                Op::TRUEDIVKV,
                Op::ITRUEDIVVV,
                Op::ITRUEDIVVK,
            ],
            "-2.3333333333333335",
        ),
        (
            [
                Op::FLOORDIVVV,
                Op::FLOORDIVVK,
                Op::FLOORDIVKV,
                Op::IFLOORDIVVV,
                Op::IFLOORDIVVK,
            ],
            "-3",
        ),
        (
            [Op::MODVV, Op::MODVK, Op::MODKV, Op::IMODVV, Op::IMODVK],
            "2",
        ),
        (
            [Op::POWVV, Op::POWVK, Op::POWKV, Op::IPOWVV, Op::IPOWVK],
            "-343",
        ),
        (
            [
                Op::LSHIFTVV,
                Op::LSHIFTVK,
                Op::LSHIFTKV,
                Op::ILSHIFTVV,
                Op::ILSHIFTVK,
            ],
            "-56",
        ),
        (
            [
                Op::RSHIFTVV,
                Op::RSHIFTVK,
                Op::RSHIFTKV,
                Op::IRSHIFTVV,
                Op::IRSHIFTVK,
            ],
            "-1",
        ),
        (
            [Op::ANDVV, Op::ANDVK, Op::ANDKV, Op::IANDVV, Op::IANDVK],
            "1",
        ),
        (
            [Op::XORVV, Op::XORVK, Op::XORKV, Op::IXORVV, Op::IXORVK],
            "-6",
        ),
        ([Op::ORVV, Op::ORVK, Op::ORKV, Op::IORVV, Op::IORVK], "-5"),
    ];
    for (driver, reenter) in support::MODES {
        for stress in [false, true] {
            let mut vm = support::start_vm(support::config(driver, reenter, stress));
            for (forms, expected) in operations {
                for (form, op) in forms.into_iter().enumerate() {
                    let mut unit = binary_unit(op);
                    let args = if form == 2 {
                        [support::int(3), support::int(0)]
                    } else {
                        [support::int(-7), support::int(3)]
                    };
                    if form == 1 || form == 4 {
                        unit.code[1] = Ins::abc(op, 0, 0, 0);
                        unit.consts.push(Constant::Int(Int::Small(3)));
                    } else if form == 2 {
                        unit.code[1] = Ins::abc(op, 0, 0, 0);
                        unit.consts.push(Constant::Int(Int::Small(-7)));
                    }
                    let result = invoke(&mut vm, &unit, &args).expect("arithmetic");
                    assert_eq!(support::repr_of(&mut vm, result), expected, "{op:?}");
                }
            }
            for op in [
                Op::MATMULVV,
                Op::MATMULVK,
                Op::MATMULKV,
                Op::IMATMULVV,
                Op::IMATMULVK,
            ] {
                let mut unit = binary_unit(op);
                unit.consts = vec![Constant::Int(Int::Small(3)), Constant::Int(Int::Small(3))];
                // CPython 3.15.2 names the in-place operator: `@=` for the in-place forms.
                let symbol = if matches!(op, Op::IMATMULVV | Op::IMATMULVK) {
                    "@="
                } else {
                    "@"
                };
                assert_eq!(
                    invoke(&mut vm, &unit, &[support::int(-7), support::int(3)])
                        .expect_err("matmul on ints"),
                    format!("TypeError: unsupported operand type(s) for {symbol}: 'int' and 'int'")
                );
            }
        }
    }
}

#[test]
fn promotion_bool_results_mixed_floats_and_inplace_mutation() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let result = invoke(
            &mut vm,
            &binary_unit(Op::ADDVV),
            &[support::int(Value::INT_MAX), support::int(1)],
        )
        .expect("promotion");
        assert!(result.is_bigint());
        assert_eq!(int::decimal_text(result), "70368744177664");
        let result =
            invoke(&mut vm, &binary_unit(Op::SUBVV), &[result, support::int(1)]).expect("demotion");
        assert_eq!(result, support::int(Value::INT_MAX));
        assert_eq!(
            invoke(
                &mut vm,
                &binary_unit(Op::ANDVV),
                &[Value::TRUE, Value::FALSE]
            )
            .expect("bool and"),
            Value::FALSE
        );
        assert_eq!(
            invoke(
                &mut vm,
                &binary_unit(Op::ORVV),
                &[Value::TRUE, support::int(2)]
            )
            .expect("mixed int and bool"),
            support::int(3)
        );
        assert_eq!(
            invoke(
                &mut vm,
                &binary_unit(Op::ADDVV),
                &[Value::TRUE, Value::from_f64(0.5)]
            )
            .expect("mixed float")
            .as_f64(),
            1.5
        );
        let result = invoke(
            &mut vm,
            &binary_unit(Op::TRUEDIVVV),
            &[support::int(0), support::int(-3)],
        )
        .expect("signed zero");
        assert_eq!(result.as_f64().to_bits(), (-0.0_f64).to_bits());
        let left = list::from_slice(&mut vm.rt, &[support::int(1)]).expect("list");
        let right =
            tuple::from_slice(&mut vm.rt, &[support::int(2), support::int(3)]).expect("tuple");
        let result =
            invoke(&mut vm, &binary_unit(Op::IADDVV), &[left, right]).expect("list inplace");
        assert_eq!(result, left);
        assert_eq!(support::repr_of(&mut vm, left), "[1, 2, 3]");
        vm.rt
            .heap()
            .verify()
            .expect("barrier and rooting invariants");
    }
}

#[test]
fn exceptional_arithmetic_does_not_write_destination() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        for op in [Op::TRUEDIVVV, Op::FLOORDIVVV, Op::MODVV] {
            let mut unit = support::function_unit(
                "atomic",
                &["old", "x", "y"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::abc(op, 0, 1, 2),
                    Ins::ad(Op::RETURN, 0, 0),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            );
            unit.exceptions.push(ExceptionEntry {
                start: 1,
                end: 2,
                target: 3,
                exc_dst: 3,
            });
            assert_eq!(
                invoke(
                    &mut vm,
                    &unit,
                    &[support::int(99), support::int(1), support::int(0)]
                )
                .expect("exception handled by foundation"),
                support::int(99)
            );
            assert_eq!(
                invoke(
                    &mut vm,
                    &binary_unit(op),
                    &[support::int(1), support::int(0)]
                )
                .expect_err("zero division"),
                "ZeroDivisionError: division by zero"
            );
        }
        assert_eq!(
            invoke(
                &mut vm,
                &binary_unit(Op::LSHIFTVV),
                &[support::int(1), support::int(-1)]
            )
            .expect_err("negative shift"),
            "ValueError: negative shift count"
        );
        assert_eq!(
            invoke(
                &mut vm,
                &binary_unit(Op::POWVV),
                &[support::int(2), support::int(-3)]
            )
            .expect("negative power")
            .as_f64(),
            0.125
        );
    }
}

#[test]
fn unary_truth_and_nan_comparison_masks() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        assert_eq!(
            invoke(&mut vm, &unary_unit(Op::POS), &[Value::TRUE]).expect("+bool"),
            support::int(1)
        );
        assert_eq!(
            invoke(&mut vm, &unary_unit(Op::INVERT), &[Value::TRUE]).expect("~bool"),
            support::int(-2)
        );
        let result =
            invoke(&mut vm, &unary_unit(Op::NEG), &[Value::from_f64(0.0)]).expect("negative zero");
        assert_eq!(result.as_f64().to_bits(), (-0.0_f64).to_bits());
        for (value, expected) in [
            (Value::NONE, false),
            (Value::FALSE, false),
            (support::int(0), false),
            (Value::from_f64(-0.0), false),
            (Value::from_f64(f64::NAN), true),
        ] {
            assert_eq!(
                invoke(&mut vm, &unary_unit(Op::BOOL), &[value]).expect("bool"),
                Value::from_bool(expected)
            );
            assert_eq!(
                invoke(&mut vm, &unary_unit(Op::NOT), &[value]).expect("not"),
                Value::from_bool(!expected)
            );
        }
        for op in [
            CmpOp::Eq,
            CmpOp::Ne,
            CmpOp::Lt,
            CmpOp::Le,
            CmpOp::Gt,
            CmpOp::Ge,
        ] {
            let holds = op == CmpOp::Ne;
            for sense in [BranchSense::IfTrue, BranchSense::IfFalse] {
                let expected = holds ^ (sense == BranchSense::IfFalse);
                assert_eq!(
                    invoke(
                        &mut vm,
                        &branch_unit(op, sense),
                        &[Value::from_f64(f64::NAN), Value::from_f64(f64::NAN)]
                    )
                    .expect("NaN branch"),
                    Value::from_bool(expected)
                );
            }
        }
        for (op, expected) in [
            (CmpOp::Eq, true),
            (CmpOp::Ne, false),
            (CmpOp::Lt, false),
            (CmpOp::Le, true),
            (CmpOp::Gt, false),
            (CmpOp::Ge, true),
        ] {
            assert_eq!(
                invoke(
                    &mut vm,
                    &branch_unit(op, BranchSense::IfTrue),
                    &[Value::from_f64(-0.0), support::int(0)]
                )
                .expect("mixed signed-zero comparison"),
                Value::from_bool(expected)
            );
        }
    }
}

fn empty_comparison(rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    list::from_slice(rt, &[])
}
fn bad_iteration(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "user iterator failed"))
}
static EMPTY_COMPARISON: MethodDef =
    MethodDef::method("__eq__", NativeFn::OneArg(empty_comparison));
static BAD_ITERATION: MethodDef = MethodDef::method("__iter__", NativeFn::NoArgs(bad_iteration));

fn native_object(vm: &mut VmThread, definition: &'static MethodDef) -> Value {
    let rt = &mut vm.rt;
    let name = string::from_str(rt, "DataCallback").expect("name");
    let base = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metatype = rt.ty(BuiltinType::Type);
    let cls =
        typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE).expect("class");
    let owner = Gc::<Type>::downcast(cls).expect("class type");
    install_native(rt, owner, definition);
    object_call::call(rt, cls, &[], Value::NONE).expect("instance")
}

fn install_native(rt: &mut Rt, owner: Gc<Type>, definition: &'static MethodDef) {
    let descriptor = descr::from_method_def(rt, owner, definition).expect("descriptor");
    let name = string::from_str(rt, definition.name).expect("method name");
    let cls = owner.value(rt);
    attribute::setattr(rt, cls, name, descriptor).expect("install callback");
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn iter_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn next_then_raise(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = string::from_str(rt, "remaining")?;
    let remaining = attribute::getattr(rt, this, name)?.as_int();
    if remaining == 0 {
        return Err(rt.raise(Exc::ValueError, "iterator failed after yielding"));
    }
    attribute::setattr(rt, this, name, support::int(remaining - 1))?;
    string::from_str(rt, "freshly allocated iterator result")
}

static ITER_SELF: MethodDef = MethodDef::method("__iter__", NativeFn::NoArgs(iter_self));
static NEXT_THEN_RAISE: MethodDef =
    MethodDef::method("__next__", NativeFn::NoArgs(next_then_raise));

fn reset_iterator(vm: &mut VmThread, iterator: Value) {
    let name = string::from_str(&mut vm.rt, "remaining").expect("counter name");
    attribute::setattr(&mut vm.rt, iterator, name, support::int(1)).expect("counter");
}

#[test]
fn partial_iterator_failures_propagate_without_committing_unpack_outputs() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let iterator = native_object(&mut vm, &ITER_SELF);
        let owner = vm.rt.type_of(iterator);
        install_native(&mut vm.rt, owner, &NEXT_THEN_RAISE);
        reset_iterator(&mut vm, iterator);
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[iterator]).expect_err("iterator error"),
            "ValueError: iterator failed after yielding"
        );
        reset_iterator(&mut vm, iterator);
        let mut unit = support::function_unit(
            "atomic_iterator",
            &["old", "source"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::UNPACK, 0, 1, 2),
                Ins::ad(Op::RETURN, 0, 0),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        unit.exceptions.push(ExceptionEntry {
            start: 1,
            end: 2,
            target: 3,
            exc_dst: 3,
        });
        assert_eq!(
            invoke(&mut vm, &unit, &[support::int(99), iterator]).expect("atomic failure"),
            support::int(99)
        );
        reset_iterator(&mut vm, iterator);
        unit.code = vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::UNPACK_EX, 0, 1, 0),
            Ins::from_bits(1),
            Ins::ad(Op::RETURN, 0, 0),
            Ins::ad(Op::RETURN, 0, 0),
        ];
        unit.exceptions = vec![ExceptionEntry {
            start: 1,
            end: 3,
            target: 4,
            exc_dst: 3,
        }];
        assert_eq!(
            invoke(&mut vm, &unit, &[support::int(99), iterator]).expect("atomic starred failure"),
            support::int(99)
        );
    }
}

#[test]
fn rich_results_are_preserved_but_fused_branches_test_their_truth() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let object = native_object(&mut vm, &EMPTY_COMPARISON);
        let result =
            invoke(&mut vm, &rich_unit(Op::CMP_EQ), &[object, object]).expect("rich result");
        assert!(result.is_list());
        assert_eq!(support::repr_of(&mut vm, result), "[]");
        assert_eq!(
            invoke(
                &mut vm,
                &branch_unit(CmpOp::Eq, BranchSense::IfTrue),
                &[object, object]
            )
            .expect("truth-tested rich result"),
            Value::FALSE
        );
        assert_eq!(
            invoke(&mut vm, &rich_unit(Op::CMP_IS), &[object, object]).expect("identity"),
            Value::TRUE
        );
        assert_eq!(
            invoke(&mut vm, &rich_unit(Op::CMP_IS_NOT), &[object, object])
                .expect("negated identity"),
            Value::FALSE
        );
        let items = tuple::from_slice(&mut vm.rt, &[support::int(1), support::int(2)])
            .expect("membership source");
        assert_eq!(
            invoke(&mut vm, &rich_unit(Op::CMP_IN), &[support::int(2), items])
                .expect("membership operand order"),
            Value::TRUE
        );
        assert_eq!(
            invoke(
                &mut vm,
                &rich_unit(Op::CMP_NOT_IN),
                &[support::int(2), items]
            )
            .expect("negated membership"),
            Value::FALSE
        );
        let large = int::from_i64(&mut vm.rt, 9_007_199_254_740_993).expect("bigint");
        assert_eq!(
            invoke(
                &mut vm,
                &branch_unit(CmpOp::Gt, BranchSense::IfTrue),
                &[large, Value::from_f64(9_007_199_254_740_992.0)]
            )
            .expect("exact generic mixed comparison"),
            Value::TRUE
        );
    }
}

#[test]
fn local_and_free_cells_have_distinct_errors_and_barriered_stores() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let local = support::function_unit(
            "local",
            &["x"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::DELETE_LOCAL, 0, 0),
                Ins::ad(Op::LOAD_LOCAL, 1, 0),
                Ins::ad(Op::RETURN, 1, 0),
            ],
        );
        assert_eq!(
            invoke(&mut vm, &local, &[support::int(1)]).expect_err("deleted local"),
            "UnboundLocalError: cannot access local variable 'x' where it is not associated with a value"
        );
        let cell = cell::new(&mut vm.rt, Value::UNBOUND).expect("cell");
        let cell_value = cell.value(&vm.rt);
        let mut load = support::function_unit(
            "load",
            &["captured"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_CELL, 1, 0),
                Ins::ad(Op::RETURN, 1, 0),
            ],
        );
        load.cells.push(CellDesc {
            name: NameIdx::new(0),
            source: CellSource::Slot(0),
            constant: false,
        });
        assert_eq!(
            invoke(&mut vm, &load, &[cell_value]).expect_err("empty local cell"),
            "UnboundLocalError: cannot access local variable 'captured' where it is not associated with a value"
        );
        let mut free = support::function_unit("free", &[], load.code.clone());
        free.names.push("captured".into());
        free.cells.push(CellDesc {
            name: NameIdx::new(0),
            source: CellSource::Closure(0),
            constant: false,
        });
        let function = support::make_function(&mut vm, &free);
        let closure = tuple::from_slice(&mut vm.rt, &[cell_value]).expect("closure");
        support::set(&mut vm, function, FunctionField::Closure, closure);
        assert_eq!(
            support::invoke(&mut vm, function, &[], &[]).expect_err("empty free cell"),
            "NameError: cannot access free variable 'captured' where it is not associated with a value in enclosing scope"
        );
        let payload = list::from_slice(&mut vm.rt, &[support::int(42)]).expect("payload");
        let mut store = support::function_unit(
            "store",
            &["captured", "value"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::STORE_CELL, 0, 1),
                Ins::ad(Op::LOAD_CELL, 2, 0),
                Ins::ad(Op::RETURN, 2, 0),
            ],
        );
        store.cells = load.cells.clone();
        assert_eq!(
            invoke(&mut vm, &store, &[cell_value, payload]).expect("cell store"),
            payload
        );
        assert_eq!(cell.get(), payload);
        store.code = vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::DELETE_CELL, 0, 0),
            Ins::ad(Op::RETURN_NONE, 0, 0),
        ];
        invoke(&mut vm, &store, &[cell_value, payload]).expect("cell delete");
        assert!(cell.is_empty());
        assert_eq!(
            invoke(&mut vm, &store, &[cell_value, payload]).expect_err("empty deletion"),
            "UnboundLocalError: cannot access local variable 'captured' where it is not associated with a value"
        );
    }
}

fn unpack_unit(count: u8) -> CodeUnit {
    support::function_unit(
        "unpack",
        &["source"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::UNPACK, 0, 0, count),
            Ins::abc(Op::BUILD_TUPLE, 6, 0, count),
            Ins::ad(Op::RETURN, 6, 0),
        ],
    )
}

#[test]
fn unpacking_errors_use_only_cpython_supported_sized_sources() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let list = list::from_slice(
            &mut vm.rt,
            &[support::int(1), support::int(2), support::int(3)],
        )
        .expect("list");
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[list]).expect_err("too many list items"),
            "ValueError: too many values to unpack (expected 2, got 3)"
        );
        let tuple = tuple::from_slice(&mut vm.rt, &[support::int(1)]).expect("tuple");
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[tuple]).expect_err("too few tuple items"),
            "ValueError: not enough values to unpack (expected 2, got 1)"
        );
        let mapping = dict::new(&mut vm.rt).expect("dict");
        let dict = Gc::<Dict>::exact(mapping).expect("exact dict");
        for key in 0..3 {
            dict::setitem(&mut vm.rt, dict, support::int(key), Value::NONE).expect("entry");
        }
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[mapping]).expect_err("too many dict keys"),
            "ValueError: too many values to unpack (expected 2, got 3)"
        );
        let text = string::from_str(&mut vm.rt, "abc").expect("text");
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[text]).expect_err("generic iterator length"),
            "ValueError: too many values to unpack (expected 2)"
        );
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[support::int(1)]).expect_err("not iterable"),
            "TypeError: cannot unpack non-iterable int object"
        );
        let object = native_object(&mut vm, &BAD_ITERATION);
        assert_eq!(
            invoke(&mut vm, &unpack_unit(2), &[object]).expect_err("user exception"),
            "TypeError: user iterator failed"
        );
        let text = string::from_str(&mut vm.rt, "😀😁").expect("fresh Unicode iteration values");
        let result = invoke(&mut vm, &unpack_unit(2), &[text]).expect("rooted generic unpack");
        assert_eq!(support::repr_of(&mut vm, result), "('😀', '😁')");
    }
}

#[test]
fn starred_unpacking_stages_outputs_and_owns_a_fresh_middle_list() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let unit = support::function_unit(
            "star",
            &["source"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::UNPACK_EX, 0, 0, 1),
                Ins::from_bits(1),
                Ins::abc(Op::BUILD_TUPLE, 6, 0, 3),
                Ins::ad(Op::RETURN, 6, 0),
            ],
        );
        let source = tuple::from_slice(
            &mut vm.rt,
            &[
                support::int(1),
                support::int(2),
                support::int(3),
                support::int(4),
            ],
        )
        .expect("tuple");
        let result = invoke(&mut vm, &unit, &[source]).expect("starred unpack");
        assert_eq!(support::repr_of(&mut vm, result), "(1, [2, 3], 4)");
        let source =
            tuple::from_slice(&mut vm.rt, &[support::int(1), support::int(2)]).expect("tuple");
        let result = invoke(&mut vm, &unit, &[source]).expect("empty star");
        assert_eq!(support::repr_of(&mut vm, result), "(1, [], 2)");
        let source = tuple::from_slice(&mut vm.rt, &[support::int(1)]).expect("tuple");
        assert_eq!(
            invoke(&mut vm, &unit, &[source]).expect_err("too few"),
            "ValueError: not enough values to unpack (expected at least 2, got 1)"
        );
        let mut atomic = support::function_unit(
            "atomic_unpack",
            &["old", "source"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::UNPACK, 0, 1, 2),
                Ins::ad(Op::RETURN_NONE, 0, 0),
                Ins::abc(Op::BUILD_TUPLE, 4, 0, 2),
                Ins::ad(Op::RETURN, 4, 0),
            ],
        );
        atomic.exceptions.push(ExceptionEntry {
            start: 1,
            end: 2,
            target: 3,
            exc_dst: 3,
        });
        let result = invoke(&mut vm, &atomic, &[support::int(99), source])
            .expect("unpack failure leaves window untouched");
        assert_eq!(support::repr_of(&mut vm, result), "(99, (1,))");
        vm.rt
            .heap()
            .verify()
            .expect("unpack roots and middle list barriers");
    }
}

#[test]
fn shaped_literals_use_the_active_window_and_publish_the_allocating_instruction_on_miss() {
    // Both destinations overlap their input. The first object is still a live operand
    // when the second allocation takes a GC step, and both use the same size-class grant.
    let mut unit = support::function_unit(
        "nested",
        &["x", "y"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::BUILD_DICT_SHAPE, 0, 0, 2),
            Ins::x(2),
            Ins::abc(Op::BUILD_DICT_SHAPE, 1, 0, 2),
            Ins::x(2),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.consts = vec![
        Constant::str(frontend::ast::PyStr::new("x")),
        Constant::str(frontend::ast::PyStr::new("y")),
        Constant::DictShape(Box::new([compiler::ConstIdx::new(0), compiler::ConstIdx::new(1)])),
    ];
    unit.positions.push(compiler::PositionEntry {
        pc: 3,
        location: compiler::Location::line(7),
    });
    for driver in [vm::Driver::Match, vm::Driver::Threaded] {
        let mut vm = support::start_vm(support::config(driver, false, false));
        let function = support::make_function(&mut vm, &unit);
        let args = [support::int(19), support::int(-4)];
        for (observed, stress) in [(false, false), (true, false), (false, true)] {
            if observed {
                vm::tracemalloc::start(&mut vm.rt, 1);
            }
            if stress {
                vm.rt.heap_mut().set_stress(gc::Stress::On);
            }
            let result = support::invoke(&mut vm, function, &args, &[]).expect("nested literal");
            if observed {
                let trace = vm::tracemalloc::object_traceback(result);
                vm::tracemalloc::stop(&mut vm.rt);
                assert_eq!(trace.expect("observed literal").frames[0].line, 7);
            }
            let dict = Gc::<Dict>::exact(result).expect("exact dict");
            assert!(dict::inline_key_owner(dict).is_some(), "missing shared key layout");
            assert_eq!(
                support::repr_of(&mut vm, result),
                "{'x': {'x': 19, 'y': -4}, 'y': -4}"
            );
        }
    }
}

#[test]
fn build_mutate_format_and_mapping_only_update() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        for op in [Op::BUILD_LIST, Op::BUILD_TUPLE, Op::BUILD_SET] {
            let unit = support::function_unit(
                "build",
                &["x", "y", "z"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::abc(op, 0, 0, 3),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            );
            let result = invoke(
                &mut vm,
                &unit,
                &[support::int(1), Value::TRUE, support::int(2)],
            )
            .expect("display");
            let length = container::len(&mut vm.rt, result).expect("length");
            assert_eq!(length, if op == Op::BUILD_SET { 2 } else { 3 });
        }
        let key = string::from_str(&mut vm.rt, "x").expect("key");
        let build = support::function_unit(
            "dict_display",
            &["k1", "v1", "k2", "v2"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::BUILD_DICT, 0, 0, 2),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        let result = invoke(
            &mut vm,
            &build,
            &[key, support::int(1), key, support::int(2)],
        )
        .expect("dict order");
        assert_eq!(support::repr_of(&mut vm, result), "{'x': 2}");
        let extend = support::function_unit(
            "star_list",
            &["target", "source"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LIST_EXTEND, 0, 1),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        let target = list::from_slice(&mut vm.rt, &[]).expect("list");
        assert_eq!(
            invoke(&mut vm, &extend, &[target, support::int(1)]).expect_err("not iterable"),
            "TypeError: Value after * must be an iterable, not int"
        );
        let object = native_object(&mut vm, &BAD_ITERATION);
        assert_eq!(
            invoke(&mut vm, &extend, &[target, object]).expect_err("iterator error not replaced"),
            "TypeError: user iterator failed"
        );
        let update = support::function_unit(
            "mapping_display",
            &["target", "source"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::DICT_UPDATE, 0, 1),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        let target = dict::new(&mut vm.rt).expect("dict");
        let pairs = tuple::from_slice(&mut vm.rt, &[]).expect("empty pair iterable");
        assert_eq!(
            invoke(&mut vm, &update, &[target, pairs]).expect_err("mapping only"),
            "TypeError: 'tuple' object is not a mapping"
        );
        for (conversion, input, expected) in [
            (CONVERSION_STR, support::int(123), "123"),
            (CONVERSION_REPR, support::int(123), "123"),
            (CONVERSION_ASCII, support::int(123), "123"),
        ] {
            let unit = support::function_unit(
                "format",
                &["value"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::abc(Op::FORMAT_VALUE, 0, 0, 0),
                    Ins::from_bits(conversion),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            );
            assert_eq!(
                support::text(invoke(&mut vm, &unit, &[input]).expect("conversion")),
                expected
            );
        }
        let spec = string::from_str(&mut vm.rt, "08x").expect("spec");
        let unit = support::function_unit(
            "format_spec",
            &["value", "spec"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::FORMAT_VALUE, 0, 0, 1),
                Ins::from_bits(FORMAT_HAS_SPEC),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        assert_eq!(
            support::text(
                invoke(&mut vm, &unit, &[support::int(123), spec]).expect("numeric format")
            ),
            "0000007b"
        );
        let left = string::from_str(&mut vm.rt, "λ").expect("left");
        let right = string::from_str(&mut vm.rt, "😀").expect("right");
        let unit = support::function_unit(
            "string",
            &["x", "y"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::BUILD_STR, 0, 0, 2),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        assert_eq!(
            support::text(invoke(&mut vm, &unit, &[left, right]).expect("bulk string build")),
            "λ😀"
        );
    }
}

#[test]
fn comprehension_mutations_and_slice_components_use_object_semantics() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let source = tuple::from_slice(&mut vm.rt, &[support::int(2), support::int(3)])
            .expect("extension source");
        for (build, add, update, expected_length) in [
            (Op::BUILD_LIST, Op::LIST_APPEND, Op::LIST_EXTEND, 3),
            (Op::BUILD_SET, Op::SET_ADD, Op::SET_UPDATE, 3),
        ] {
            let unit = support::function_unit(
                "comprehension",
                &["first", "rest"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::abc(build, 4, 0, 0),
                    Ins::ad(add, 4, 0),
                    Ins::ad(update, 4, 1),
                    Ins::ad(Op::RETURN, 4, 0),
                ],
            );
            let result = invoke(&mut vm, &unit, &[support::int(1), source])
                .expect("comprehension mutations");
            assert_eq!(
                container::len(&mut vm.rt, result).expect("length"),
                expected_length
            );
            assert!(container::contains(&mut vm.rt, result, support::int(3)).expect("contains"));
        }
        let mapping = dict::new(&mut vm.rt).expect("mapping");
        let target = Gc::<Dict>::exact(mapping).expect("dict");
        let key = string::from_str(&mut vm.rt, "x").expect("key");
        dict::setitem(&mut vm.rt, target, key, support::int(2)).expect("later value");
        let unit = support::function_unit(
            "dict_comprehension",
            &["key", "value", "mapping"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::BUILD_DICT, 4, 0, 0),
                Ins::abc(Op::DICT_SET, 4, 0, 1),
                Ins::ad(Op::DICT_UPDATE, 4, 2),
                Ins::ad(Op::RETURN, 4, 0),
            ],
        );
        let result = invoke(&mut vm, &unit, &[key, support::int(1), mapping]).expect("dict update");
        assert_eq!(support::repr_of(&mut vm, result), "{'x': 2}");
        for (count, expected) in [(2, "slice(1, 7, None)"), (3, "slice(1, 7, -2)")] {
            let unit = support::function_unit(
                "slice",
                &["start", "stop", "step"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::abc(Op::BUILD_SLICE, 0, 0, count),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            );
            let result = invoke(
                &mut vm,
                &unit,
                &[support::int(1), support::int(7), support::int(-2)],
            )
            .expect("slice construction");
            assert_eq!(support::repr_of(&mut vm, result), expected);
        }
    }
}

#[test]
fn wide_operands_overlap_copy_and_common_constants() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let mut code = vec![Ins::ad(Op::ENTER, 0, 0)];
        code.extend(Ins::wide_abc(Op::COPY_RANGE, 300, 0, 2));
        code.extend(Ins::wide_abc(Op::SUBKV, 302, 301, 0));
        code.extend(Ins::wide_ad(Op::RETURN, 302, 0));
        let mut unit = support::function_unit("wide", &["x", "y"], code);
        unit.framesize = 304;
        unit.consts.push(Constant::Int(Int::Small(-7)));
        assert_eq!(
            invoke(&mut vm, &unit, &[support::int(0), support::int(3)]).expect("wide arithmetic"),
            support::int(-10)
        );
        let overlap = support::function_unit(
            "copy",
            &["a", "b", "c"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::COPY_RANGE, 1, 0, 3),
                Ins::abc(Op::BUILD_TUPLE, 4, 0, 4),
                Ins::ad(Op::RETURN, 4, 0),
            ],
        );
        let result = invoke(
            &mut vm,
            &overlap,
            &[support::int(1), support::int(2), support::int(3)],
        )
        .expect("memmove");
        assert_eq!(support::repr_of(&mut vm, result), "(1, 1, 2, 3)");
        let common = support::function_unit(
            "constant",
            &[],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_COMMON_CONST, 0, CommonConst::Tuple as u16),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        assert_eq!(
            invoke(&mut vm, &common, &[]).expect("unshadowable tuple"),
            vm.rt.ty(BuiltinType::Tuple).value(&vm.rt)
        );
    }
}

#[test]
fn taken_backward_comparison_branch_services_pending_async_exception() {
    for (driver, reenter) in support::MODES {
        let mut vm = support::start_vm(support::config(driver, reenter, true));
        let flags = CmpFlags::new(CmpOp::Gt, BranchSense::IfTrue).to_u8();
        let mut unit = support::function_unit(
            "countdown",
            &["n"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_SMALLINT, 1, 1),
                Ins::abc(Op::SUBVV, 0, 0, 1),
                Ins::abc(Op::BR_CMP_VK, 0, 0, flags),
                Ins::from_bits((-3_i32) as u32),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        unit.consts.push(Constant::Int(Int::Small(0)));
        unit.loops.push(2);
        assert_eq!(
            invoke(&mut vm, &unit, &[support::int(3)]).expect("countdown"),
            support::int(0)
        );
        let message = string::from_str(&mut vm.rt, "stop").expect("message");
        let cls = vm.rt.ty(BuiltinType::ValueError).value(&vm.rt);
        let exception =
            object_call::call(&mut vm.rt, cls, &[message], Value::NONE).expect("exception");
        vm.request_async_exception(exception);
        assert_eq!(
            invoke(&mut vm, &unit, &[support::int(3)]).expect_err("back edge poll"),
            "ValueError: stop"
        );
    }
}
