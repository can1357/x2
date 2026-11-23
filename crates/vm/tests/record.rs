//! The trace recorder (docs/contracts/jit.md §5): the documented text for a small loop, the
//! same text from every driver, clean aborts on exceptions, deep calls and inner loops, and
//! no change to any result.
#![cfg(not(x2_no_hot))]

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Exc, Gc, Name, intern};
use support::{MODES, config, describe_pending, repr_of, start_vm as start};
use vm::record::FORMAT_LINE;
use vm::state::Record;
use vm::{Driver, VmConfig, VmThread, call, coro, function};

/// A recording interpreter (in-memory output) with the given thresholds.
fn recording(driver: Driver, step_reenter: bool, hot_loop: u16, hot_func: u16) -> support::TestVm {
    let mut vm = start(VmConfig {
        hot_loop,
        hot_func,
        record: Record::Buffer,
        ..config(driver, step_reenter, false)
    });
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
    let module_name = intern::intern_static(&mut vm.rt, "__record_test__").expect("name");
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

/// Runs `source` in every driver mode with the given thresholds; checks that each mode
/// produces `expected` and the same recording, and returns that recording.
fn record_everywhere(source: &str, expected: &str, hot_loop: u16, hot_func: u16) -> String {
    let mut first: Option<String> = None;
    for (driver, step_reenter) in MODES {
        let mut vm = recording(driver, step_reenter, hot_loop, hot_func);
        assert_eq!(run(&mut vm, source), expected, "{driver:?} {step_reenter}");
        let text = vm.take_recording();
        match &first {
            None => first = Some(text),
            Some(previous) => assert_eq!(
                &text, previous,
                "{driver:?} step_reenter={step_reenter} recorded differently"
            ),
        }
    }
    first.expect("four modes ran")
}

/// `f`'s loop: header pc 4 (`s += i`), back edge pc 6 (`BR_CMP_VV`), entered by a forward
/// `JMP` to the test.
const SMALL: &str = "\
def f(n):
    s = 0
    i = 0
    while i < n:
        s += i
        i += 1
    return s
result = f(10)
";

#[test]
fn a_small_loop_records_the_documented_text() {
    let text = record_everywhere(SMALL, "45", 2, 1000);
    let expected = format!(
        "{FORMAT_LINE}
trace 1 start f (<test>:1) loop pc 4-6 line 5
  -- d0 f (<test>:1)
  0000 d0 pc 4 IADDVV r1, r1, r2
        in r1:int r2:int
        out r1:int
        guard r1 is int
        guard r2 is int
        guard no int overflow
        snapshot pc 4 r0-r2
  0001 d0 pc 5 IADDVK r2, r2, K[0]=1 [IADDVK_ONE]
        in r2:int
        out r2:int
        guard no int overflow
        snapshot pc 5 r0-r2
  0002 d0 pc 6 BR_CMP_VV r2, r0, 2, ->4
        in r2:int r0:int
        guard r0 is int
        guard branch taken (exit: pc 8)
        snapshot pc 6 r0-r2
trace 1 end loop closed: 3 instructions, 6 guards, 3 exits

"
    );
    assert_eq!(text, expected);
}

#[test]
fn nothing_is_recorded_without_record() {
    let mut vm = start(VmConfig {
        hot_loop: 2,
        ..config(Driver::Threaded, false, false)
    });
    vm::callables::install(&mut vm).expect("callable attributes");
    assert_eq!(run(&mut vm, SMALL), "45");
    assert_eq!(vm.take_recording(), "");
}

/// A loop calling one level down (recorded through the call) and one calling four levels
/// down (aborted at the fourth).
const CALLS: &str = "\
def d4(x):
    return x
def d3(x):
    return d4(x)
def d2(x):
    return d3(x)
def d1(x):
    return d2(x)
def shallow(n):
    i = 0
    while i < n:
        i = d4(i) + 1
    return i
def deep(n):
    i = 0
    while i < n:
        i = d1(i) + 1
    return i
result = (shallow(6), deep(6))
";

#[test]
fn calls_are_recorded_and_deep_calls_abort() {
    let text = record_everywhere(CALLS, "(6, 6)", 2, 2);
    assert!(text.starts_with(FORMAT_LINE), "{text}");
    for line in [
        "trace 1 start shallow (<test>:9) loop pc 3-8 line 12\n",
        "  -- d1 d4 (<test>:1)\n",
        "  -- d0 shallow (<test>:9)\n",
        "trace 2 start deep (<test>:14) loop pc 3-8 line 17\n",
        "  -- d3 d3 (<test>:3)\n",
        "hot function d4 (<test>:1)\n",
    ] {
        assert!(text.contains(line), "missing {line:?} in\n{text}");
    }
    assert!(text.contains("trace 1 end loop closed: "), "{text}");
    assert!(text.contains("trace 2 abort call depth: "), "{text}");
    assert!(
        !text.contains("  -- d4 "),
        "nothing recorded past the limit:\n{text}"
    );
}

/// The inner loop gets hot first and closes; the outer loop's recording reaches the inner
/// loop's back edge and aborts.
const NESTED: &str = "\
def f(n):
    t = 0
    i = 0
    while i < n:
        j = 0
        while j < 5:
            j += 1
        t += j
        i += 1
    return t
result = f(4)
";

#[test]
fn an_inner_loop_aborts_the_outer_recording() {
    let text = record_everywhere(NESTED, "20", 2, 1000);
    let first = text
        .find("trace 1 end loop closed: ")
        .expect("inner loop closed");
    let second = text
        .find("trace 2 abort inner loop: ")
        .expect("outer loop aborted");
    assert!(first < second, "{text}");
    let events = text
        .lines()
        .filter(|line| line.starts_with("trace "))
        .count();
    assert_eq!(events, 4, "two starts, two ends:\n{text}");
}

/// The third iteration raises inside the recorded loop and catches it.
const RAISING: &str = "\
def f(n):
    i = 0
    hits = 0
    while i < n:
        i += 1
        try:
            if i == 3:
                raise ValueError
        except ValueError:
            hits += 1
    return hits
result = f(6)
";

#[test]
fn an_exception_aborts_the_recording_cleanly() {
    // The loop test sits at the bottom and is entered by a forward `JMP`, so the first back
    // edge precedes the first iteration: with a threshold of 3 the trip follows the third
    // back edge and the recording covers the third iteration, the raising one.
    let text = record_everywhere(RAISING, "1", 3, 1000);
    assert!(
        text.contains("trace 1 start f (<test>:1) loop pc "),
        "{text}"
    );
    assert!(
        text.contains("RAISE"),
        "the raising instruction is logged:\n{text}"
    );
    assert!(text.contains("trace 1 abort exception: "), "{text}");
    // The loop was recorded once; later trips do not record it again.
    assert_eq!(text.matches("start f").count(), 1, "{text}");
}

#[test]
fn recording_changes_no_result_under_gc_stress() {
    let mut vm = start(VmConfig {
        gc_stress: true,
        hot_loop: 1,
        hot_func: 1,
        record: Record::Buffer,
        ..config(Driver::Threaded, false, false)
    });
    vm::callables::install(&mut vm).expect("callable attributes");
    assert_eq!(run(&mut vm, SMALL), "45");
    assert!(vm.take_recording().contains("trace 1 end loop closed: "));
}
