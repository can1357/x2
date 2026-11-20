//! Hot counters (docs/contracts/jit.md §2): loop and function-entry counters trip at their
//! thresholds on both drivers, with and without step re-entry, `--no-hot` never trips, and
//! counting changes no result.
#![cfg(not(x2_no_hot))]

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Exc, Gc, Name, intern};
use support::{MODES, config, describe_pending, repr_of, start_vm as start};
use vm::{Driver, VmConfig, VmThread, call, coro, function};

/// An interpreter for `config` with the protocols source programs use.
fn interpreter(config: VmConfig) -> support::TestVm {
    let mut vm = start(config);
    vm::callables::install(&mut vm).expect("callable attributes");
    coro::install(&mut vm).expect("resumable protocols");
    vm::modules::install(&mut vm).expect("module attributes");
    vm::class::install(&mut vm).expect("class protocols");
    vm
}

/// Runs `source` as a module (with `ValueError` bound) and returns `repr(result)`.
fn run(vm: &mut VmThread, source: &str) -> String {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "<test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {}", describe_pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let module_key = vm.rt.name(Name::DunderName);
    let module_name = intern::intern_static(&mut vm.rt, "__hot_test__").expect("name");
    dict::setitem(&mut vm.rt, namespace, module_key, module_name).expect("module name");
    let ty = vm.rt.ty(Exc::ValueError.builtin());
    let (name, value) = (ty.name.get(), ty.value(&vm.rt));
    dict::setitem(&mut vm.rt, namespace, name, value).expect("ValueError");
    let function = function::new(vm, code, globals, globals).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("run: {}", describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "result").expect("key");
    let result: Value = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("result");
    repr_of(vm, result)
}

/// `f` runs 25 back edges per call (the loop test sits at the bottom, reached by a forward
/// jump first); the module loop runs 7 calls and 7 back edges of its own.
const COUNTED: &str = "\
def f(n):
    i = 0
    while i < n:
        i += 1
    return i
k = 0
total = 0
while k < 7:
    total += f(25)
    k += 1
result = total
";

/// A configuration with the given thresholds.
fn thresholds(driver: Driver, step_reenter: bool, hot_loop: u16, hot_func: u16) -> VmConfig {
    VmConfig {
        hot_loop,
        hot_func,
        ..config(driver, step_reenter, false)
    }
}

#[test]
fn counters_trip_at_their_thresholds_on_every_driver() {
    for (driver, step_reenter) in MODES {
        let mut vm = interpreter(thresholds(driver, step_reenter, 10, 3));
        assert_eq!(run(&mut vm, COUNTED), "175");
        // `f`'s loop: 7 × 25 = 175 back edges → 17 trips; the module loop's 7 back edges stay
        // below 10. `f` entered 7 times → 2 trips; the module once → none.
        assert_eq!(
            vm.hot_trips(),
            (17, 2),
            "{driver:?} step_reenter={step_reenter}"
        );
    }
}

#[test]
fn a_threshold_of_one_trips_at_every_count() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut vm = interpreter(thresholds(driver, false, 1, 1));
        assert_eq!(run(&mut vm, COUNTED), "175");
        // Every back edge (175 in `f`, 7 in the module) and every entry (7 + 1) trips.
        assert_eq!(vm.hot_trips(), (182, 8), "{driver:?}");
    }
}

#[test]
fn no_hot_never_trips() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut vm = interpreter(VmConfig {
            hot: false,
            ..thresholds(driver, false, 1, 1)
        });
        assert_eq!(run(&mut vm, COUNTED), "175");
        assert_eq!(vm.hot_trips(), (0, 0), "{driver:?}");
    }
}

/// Nested loops, calls inside loops, `break`, `continue` and a caught exception in a loop.
const MIXED: &str = "\
def inner(x):
    acc = 0
    j = 0
    while j < x:
        j += 1
        if j % 3 == 0:
            continue
        acc += j
    return acc
def guarded(i):
    try:
        if i % 5 == 0:
            raise ValueError
        return i
    except ValueError:
        return -1
total = 0
i = 0
while True:
    i += 1
    if i > 40:
        break
    total += inner(i % 7) + guarded(i)
result = (total, i)
";

#[test]
fn counting_and_tripping_change_no_result() {
    let expected = {
        let mut vm = interpreter(VmConfig {
            hot: false,
            ..config(Driver::Match, false, false)
        });
        run(&mut vm, MIXED)
    };
    assert_eq!(expected, "(848, 41)");
    for (driver, step_reenter) in MODES {
        for (hot_loop, hot_func) in [(1, 1), (2, 3), (1000, 1000)] {
            let mut vm = interpreter(thresholds(driver, step_reenter, hot_loop, hot_func));
            assert_eq!(
                run(&mut vm, MIXED),
                expected,
                "{driver:?} step_reenter={step_reenter} thresholds {hot_loop}/{hot_func}"
            );
        }
    }
}

#[test]
fn trips_under_gc_stress_change_no_result() {
    let mut vm = interpreter(VmConfig {
        gc_stress: true,
        ..thresholds(Driver::Threaded, false, 1, 1)
    });
    assert_eq!(run(&mut vm, COUNTED), "175");
    assert_eq!(vm.hot_trips(), (182, 8));
}
