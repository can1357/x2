//! Both drivers, normally and with step re-entry, on hand-assembled programs made only of the
//! foundation's opcodes (`ENTER NOP MOVE CLEAR LOAD_CONST LOAD_SMALLINT LOAD_NONE LOAD_BOOL
//! JMP BR_TRUE BR_FALSE ADDVV RETURN RETURN_NONE WIDE`): results must be identical, the
//! recursion depth must come back to zero, exceptions must unwind through the exception
//! table or out of the entry frame with a traceback.

mod support;

use abi::{Ins, Op, Value};
use compiler::{Constant, ExceptionEntry, Int, Location, PositionEntry};
use objects::{Name, attribute, intern};
use support::{
    MODES, config, describe, describe_pending, function_unit, int, invoke, make_function, repr_of,
    start_vm as start,
};
use vm::{Driver, VmThread, traceback};

/// `s = sum(range(1, 1001))` by a count-down loop, then `s + 100000` (a WIDE immediate),
/// `+ 0.5` (int + float: the slow path), skipping a `LOAD_NONE` with `BR_FALSE`/`JMP`.
fn counting_program() -> compiler::CodeUnit {
    let code = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::aj(Op::LOAD_SMALLINT, 0, 0),
        Ins::ad(Op::LOAD_CONST, 1, 0),
        Ins::aj(Op::LOAD_SMALLINT, 2, -1),
        Ins::ad(Op::NOP, 0, 0),
        // pc 5: loop body
        Ins::abc(Op::ADDVV, 0, 0, 1),
        Ins::abc(Op::ADDVV, 1, 1, 2),
        Ins::aj(Op::BR_TRUE, 1, -3),
        Ins::ad(Op::MOVE, 3, 0),
        Ins::ad(Op::CLEAR, 4, 2),
    ]
    .into_iter()
    .chain(Ins::wide_aj(Op::LOAD_SMALLINT, 4, 100_000))
    .chain([
        Ins::abc(Op::ADDVV, 3, 3, 4),
        Ins::ad(Op::LOAD_CONST, 5, 1),
        Ins::abc(Op::ADDVV, 3, 3, 5),
        Ins::ad(Op::LOAD_BOOL, 4, 1),
        Ins::aj(Op::BR_FALSE, 4, 1),
        Ins::aj(Op::JMP, 0, 1),
        Ins::ad(Op::LOAD_NONE, 3, 0),
        Ins::ad(Op::RETURN, 3, 0),
    ])
    .collect();
    let mut unit = function_unit("count", &[], code);
    unit.consts = vec![Constant::Int(Int::Small(1000)), Constant::float(0.5)];
    unit.loops = vec![5];
    unit
}

/// `(2**46 - 1) + 1`: the INT fast path overflows into the big-int slow path.
fn overflow_program() -> compiler::CodeUnit {
    let code = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::ad(Op::LOAD_CONST, 0, 0),
        Ins::aj(Op::LOAD_SMALLINT, 1, 1),
        Ins::abc(Op::ADDVV, 2, 0, 1),
        Ins::ad(Op::RETURN, 2, 0),
    ];
    let mut unit = function_unit("overflow", &[], code);
    unit.consts = vec![Constant::Int(Int::Small(Value::INT_MAX))];
    unit
}

/// `None + 1` at pc 3, caught by an exception-table region whose handler returns the
/// exception (stored in r3).
fn caught_program() -> compiler::CodeUnit {
    let code = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::ad(Op::LOAD_NONE, 0, 0),
        Ins::aj(Op::LOAD_SMALLINT, 1, 1),
        Ins::abc(Op::ADDVV, 2, 0, 1),
        Ins::ad(Op::RETURN_NONE, 0, 0),
        Ins::ad(Op::RETURN, 3, 0),
    ];
    let mut unit = function_unit("caught", &[], code);
    unit.exceptions = vec![ExceptionEntry {
        start: 3,
        end: 4,
        target: 5,
        exc_dst: 3,
    }];
    unit.positions = vec![
        PositionEntry {
            pc: 0,
            location: Location::line(1),
        },
        PositionEntry {
            pc: 3,
            location: Location::line(4),
        },
        PositionEntry {
            pc: 4,
            location: Location::line(5),
        },
    ];
    unit
}

/// `None + 1` with no handler: the exception leaves the entry frame.
fn uncaught_program() -> compiler::CodeUnit {
    let mut unit = caught_program();
    unit.name = "boom".into();
    unit.qualname = "boom".into();
    unit.exceptions.clear();
    unit
}

/// Runs `unit` as a function with no arguments.
fn run(vm: &mut VmThread, unit: &compiler::CodeUnit) -> Result<Value, String> {
    let function = make_function(vm, unit);
    let result = invoke(vm, function, &[], &[]);
    assert_eq!(vm.rt.th.depth, 0, "every frame pop uncounts its frame");
    result
}

#[test]
fn every_mode_computes_the_same_results() {
    let mut outcomes = Vec::new();
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, false));
        let counted = run(&mut vm, &counting_program()).expect("counting program runs");
        let overflow = run(&mut vm, &overflow_program()).expect("overflow program runs");
        assert!(overflow.is_bigint(), "{overflow:?}");
        let overflow = repr_of(&mut vm, overflow);
        outcomes.push((counted.to_bits(), overflow));
    }
    assert!(
        outcomes[0].0 == Value::from_f64(600_500.5).to_bits(),
        "{:?}",
        Value::from_bits(outcomes[0].0)
    );
    assert_eq!(outcomes[0].1, "70368744177664");
    assert!(
        outcomes.iter().all(|outcome| *outcome == outcomes[0]),
        "{outcomes:?}"
    );
}

#[test]
fn exception_table_hits_store_the_exception() {
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, false));
        let exception = run(&mut vm, &caught_program()).expect("the handler returns the exception");
        assert_eq!(vm.rt.type_name(exception).to_string(), "TypeError");
        assert!(!vm.rt.is_pending());
        let traceback =
            traceback::exception_field(&mut vm.rt, exception, Name::Traceback).expect("traceback");
        let key = intern::intern_static(&mut vm.rt, "tb_lineno").expect("intern");
        let line = attribute::getattr(&mut vm.rt, traceback, key).expect("tb_lineno");
        assert_eq!(line, int(4));
        let key = intern::intern_static(&mut vm.rt, "tb_next").expect("intern");
        assert_eq!(
            attribute::getattr(&mut vm.rt, traceback, key).expect("tb_next"),
            Value::NONE
        );
    }
}

#[test]
fn uncaught_exceptions_leave_the_entry_frame_with_a_traceback() {
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, false));
        let function = make_function(&mut vm, &uncaught_program());
        let callable = function.value(&vm.rt);
        assert!(vm::call::call_python(&mut vm, callable, &[], Value::NONE).is_err());
        assert_eq!(vm.rt.th.depth, 0);
        let exception = vm.rt.take_exception();
        let message = describe(&mut vm, exception);
        assert!(
            message.starts_with("TypeError: unsupported operand type(s) for +"),
            "{message}"
        );
        let printed = traceback::format_exception(&mut vm, exception);
        assert!(
            printed.starts_with(
                "Traceback (most recent call last):\n  File \"<test>\", line 4, in boom\n"
            ),
            "{printed}"
        );
        assert!(printed.ends_with(&format!("{message}\n")), "{printed}");
    }
}

#[test]
fn programs_survive_collection_at_every_allocation() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut vm = start(config(driver, false, true));
        let counted = run(&mut vm, &counting_program()).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(counted.to_bits(), Value::from_f64(600_500.5).to_bits());
        let exception = run(&mut vm, &caught_program()).expect("caught");
        assert_eq!(vm.rt.type_name(exception).to_string(), "TypeError");
        assert!(
            run(&mut vm, &uncaught_program()).is_err(),
            "uncaught program returned"
        );
        vm.rt.heap().verify().expect("heap verifies");
        assert!(!vm.rt.is_pending(), "{}", describe_pending(&mut vm));
    }
}
