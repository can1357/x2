//! Calls of a generator's bound `__next__` (`step = g.__next__; step()`), which the quickened
//! call resumes in the caller's driver (`CALL_NATIVE`, `Intrinsic::GeneratorNext`), in the three
//! quickening modes and both drivers. Expectations recorded with CPython 3.15.2.
//!
//! Budget: four bootstrapped interpreters, one small program each, no GC stress.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{Driver, Quicken, VmConfig, VmThread, call, function};

/// Hot loops over bound `__next__` calls: a plain stream, exhaustion (`StopIteration` at the
/// call, with and without a value), a running generator, several callees at one site (another
/// generator, a range iterator's wrapper, a `method` over the same slot wrapper), an exception
/// out of the body, a receiver the wrapper rejects, a wrong argument count, a profile function
/// installed mid-loop, the method-call form, a generator stepping another, and the frame the
/// body sees as its caller.
const PROGRAM: &str = r#"import sys
import types

def squares(n):
    for i in range(n):
        yield i * i

def lcg(seed):
    while True:
        seed = (seed * 3877 + 29573) % 139968
        yield seed

def stepped(n):
    step = lcg(42).__next__
    t = 0
    for _ in range(n):
        t += step() % 7
    return t
r1 = [stepped(n) for n in (0, 1, 50, 200)]

def exhausts(n):
    step = squares(n).__next__
    out = []
    for _ in range(n + 3):
        try:
            out.append(step())
        except StopIteration as stop:
            out.append(("stop", stop.args))
    return out
r2 = exhausts(3)

def returns_value():
    def body():
        yield 1
        return "done"
    step = body().__next__
    out = [step()]
    for _ in range(2):
        try:
            step()
        except StopIteration as stop:
            out.append(stop.value)
    return out
r3 = returns_value()

def reenters(holder):
    while True:
        try:
            holder[0]()
        except ValueError as error:
            yield str(error)

def running():
    holder = [None]
    holder[0] = reenters(holder).__next__
    return [holder[0]() for _ in range(3)]
r4 = running()

def mixed(n):
    steps = [squares(n).__next__, iter(range(n)).__next__, lcg(1).__next__,
             types.MethodType(type(squares(0)).__next__, squares(n))]
    t = 0
    for _ in range(n):
        for step in steps:
            t += step()
    return t
r5 = [mixed(n) for n in (1, 30)]

def raises():
    def body():
        yield 1
        raise KeyError("inside")
    step = body().__next__
    out = [step()]
    for _ in range(2):
        try:
            step()
        except (KeyError, StopIteration) as error:
            out.append(type(error).__name__)
    return out
r6 = raises()

def wrong_receiver():
    step = types.MethodType(type(squares(0)).__next__, 5)
    out = []
    for _ in range(40):
        try:
            step()
        except TypeError as error:
            out = str(error)
    return out
r7 = wrong_receiver()

def with_arguments():
    step = squares(3).__next__
    out = []
    for _ in range(40):
        try:
            step(1)
        except TypeError as error:
            out = str(error)
    return out, step()
r8 = with_arguments()

def traced():
    events = []
    def profile(frame, event, arg):
        if event in ("c_call", "c_return"):
            events.append((event, getattr(arg, "__name__", None)))
    step = squares(100).__next__
    t = 0
    for i in range(60):
        if i == 50:
            sys.setprofile(profile)
        t += step()
        if i == 51:
            sys.setprofile(None)
    return t, [event for event in events if event[1] == "__next__"]
r9 = traced()

def method_form(n):
    g = squares(n)
    t = 0
    for _ in range(n):
        t += g.__next__()
    return t
r10 = [method_form(n) for n in (1, 40)]

def nested(n):
    def inner():
        i = 0
        while True:
            i += 1
            yield i
    def outer():
        step = inner().__next__
        while True:
            yield step() * 2
    step = outer().__next__
    t = 0
    for _ in range(n):
        t += step()
    return t
r11 = nested(50)

def frames():
    def body():
        yield sys._getframe(1).f_code.co_name
    step = body().__next__
    for _ in range(40):
        step2 = body().__next__
        name = step2()
    return name
r12 = frames()

result = "\n".join(
    f"{name} {value}"
    for name, value in sorted(globals().items())
    if name[:1] == "r" and name[1:].isdigit()
)
"#;

/// CPython 3.15.2's `result` for [`PROGRAM`], one line per `rN`.
const EXPECTED: [&str; 12] = [
    "r1 [0, 2, 162, 600]",
    "r10 [0, 20540]",
    "r11 2550",
    "r12 frames",
    "r2 [0, 1, 4, ('stop', ()), ('stop', ()), ('stop', ())]",
    "r3 [1, 'done', None]",
    "r4 ['generator already executing', 'generator already executing', 'generator already executing']",
    "r5 [33450, 2069356]",
    "r6 [1, 'KeyError', 'StopIteration']",
    "r7 descriptor '__next__' requires a 'generator' object but received a 'int'",
    "r8 ('expected 0 arguments, got 1', 0)",
    "r9 (70210, [])",
];

fn interpreter(driver: Driver, quicken: Quicken) -> Box<vm::Interpreter> {
    let mut interp = support::start(VmConfig {
        quicken,
        ..support::config(driver, false, false)
    });
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn result(vm: &mut VmThread) -> String {
    let unit = vm::source::compile(
        vm,
        PROGRAM.as_bytes(),
        "<generator_step>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "result").expect("key");
    let text = dict::getitem(&mut vm.rt, namespace, key).expect("result");
    support::text(text)
}

#[test]
fn bound_generator_next_calls_match_cpython() {
    for (driver, quicken) in [
        (Driver::Match, Quicken::On),
        (Driver::Match, Quicken::Off),
        (Driver::Match, Quicken::DeoptStress),
        (Driver::Threaded, Quicken::On),
    ] {
        let mut interp = interpreter(driver, quicken);
        let vm = interp.main_context_mut();
        assert_eq!(result(vm), EXPECTED.join("\n"), "{driver:?} {quicken:?}");
    }
}
