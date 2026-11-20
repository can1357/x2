//! The fast call forms (`CALL_PY_EXACT` with defaults, bound methods and callable instances,
//! `CALL_KW_PY_EXACT`, `CALL_BUILTIN_TYPE`) keep CPython's results, errors and depth in every
//! quickening mode, both drivers and step re-entry, including their guard failures.
//! Expected values were recorded on CPython 3.14.6.

mod support;

use abi::{Op, Value};
use objects::dict::{self, Dict};
use objects::{BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, descr, intern};
use support::{MODES, config, describe_pending, int, invoke, repr_of, start_vm as start};
use vm::code::Code;
use vm::function::Function;
use vm::quicken::SiteKind;
use vm::{Quicken, VmThread, callables, class};

const QUICKEN_MODES: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];
const WARMUP: i64 = 64;

fn interpreter(driver: vm::Driver, step: bool, quicken: Quicken) -> support::TestVm {
    let mut settings = config(driver, step, true);
    settings.quicken = quicken;
    settings.cache_stats = true;
    start(settings)
}

fn build_class(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: this definition is installed only in a VmThread runtime.
    class::build_class(unsafe { VmThread::from_rt(rt) }, args, names)
}

static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class));

fn dict_set(vm: &mut VmThread, dictionary: Value, name: &'static str, value: Value) {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(dictionary).expect("dict"),
        name,
        value,
    )
    .expect("set");
}

fn get(vm: &mut VmThread, dictionary: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(dictionary).expect("dict"),
        name,
    )
    .expect("get")
}

fn function(vm: &mut VmThread, globals: Value, name: &'static str) -> Gc<Function> {
    Gc::<Function>::exact(get(vm, globals, name)).expect("function")
}

/// Runs `text` as a module whose builtins are the types these tests call; returns its
/// globals.
fn source(vm: &mut VmThread, text: &str) -> Value {
    callables::install(vm).expect("attributes");
    class::install(vm).expect("super");
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    for (name, builtin) in [
        ("object", BuiltinType::Object),
        ("type", BuiltinType::Type),
        ("int", BuiltinType::Int),
        ("bool", BuiltinType::Bool),
        ("float", BuiltinType::Float),
        ("str", BuiltinType::Str),
        ("list", BuiltinType::List),
        ("tuple", BuiltinType::Tuple),
        ("dict", BuiltinType::Dict),
        ("set", BuiltinType::Set),
        ("range", BuiltinType::Range),
        ("Exception", BuiltinType::Exception),
        ("ValueError", BuiltinType::ValueError),
        ("TypeError", BuiltinType::TypeError),
        ("StopIteration", BuiltinType::StopIteration),
        ("RecursionError", BuiltinType::RecursionError),
    ] {
        let value = vm.rt.ty(builtin).value(&vm.rt);
        dict_set(vm, builtins, name, value);
    }
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build class");
    dict_set(vm, builtins, "__build_class__", build);
    let globals = dict::new(&mut vm.rt).expect("globals");
    let name = intern::intern_static(&mut vm.rt, "callsfast").expect("module name");
    dict_set(vm, globals, "__name__", name);
    let unit = vm::source::compile(
        vm,
        text.as_bytes(),
        "<fast calls>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    let code = vm.load_code(&unit).expect("code");
    let module = vm::function::new(vm, code, globals, builtins).expect("module function");
    vm::call::run_with_locals(vm, module, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    globals
}

/// The opcode a call instruction currently executes as.
fn execution_op(code: Gc<Code>, at: usize) -> Op {
    // SAFETY: at is an instruction start of this live, verified code object.
    unsafe { code.words().add(at).read().op().expect("opcode") }
}

/// The starts of the instructions whose canonical opcode is `op`.
fn sites(code: Gc<Code>, op: Op) -> Vec<usize> {
    code.canon()
        .iter()
        .enumerate()
        .filter(|(_, word)| word.op() == Some(op))
        .map(|(at, _)| at)
        .collect()
}

/// Asserts every `canonical` call of `caller` runs as `form` with quickening on, as the
/// canonical opcode with it off, and as one of the two under stress.
fn assert_forms(caller: Gc<Function>, canonical: Op, form: Op, quicken: Quicken) {
    let code = caller.code();
    let starts = sites(code, canonical);
    assert!(!starts.is_empty(), "{canonical:?} in {:?}", code.name());
    for at in starts {
        let op = execution_op(code, at);
        match quicken {
            Quicken::On => assert_eq!(op, form, "site {at}"),
            Quicken::Off => assert_eq!(op, canonical, "site {at}"),
            Quicken::DeoptStress => assert!(op == form || op == canonical, "{op:?}"),
        }
    }
}

fn call_stats(vm: &VmThread) -> vm::quicken::KindStats {
    vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize]
}

fn call_repr(vm: &mut VmThread, caller: Gc<Function>, args: &[Value]) -> String {
    let value = invoke(vm, caller, args, &[]).unwrap_or_else(|error| panic!("{error}"));
    repr_of(vm, value)
}

fn run(vm: &mut VmThread, globals: Value, name: &'static str) {
    let callee = function(vm, globals, name);
    invoke(vm, callee, &[], &[]).unwrap_or_else(|error| panic!("{error}"));
}

const DEFAULTS: &str = "\
def f(a, b=2, c=3):
    return (a, b, c)
def one(x):
    return f(x)
def two(x):
    return f(x, 5)
class C:
    def m(self, a, b=10):
        return a + b
def method(o, x):
    return o.m(x)
def other(a, b=100, c=200):
    return [a, b, c]
def new_defaults():
    f.__defaults__ = (20, 30)
def no_defaults():
    f.__defaults__ = None
def new_code():
    f.__code__ = other.__code__
def r(n, k=1):
    return r(n + k)
def deep():
    try:
        r(0)
    except RecursionError as error:
        return str(error)
";

#[test]
fn trailing_defaults_fill_on_the_exact_path_and_follow_the_function_version() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, DEFAULTS);
            let one = function(&mut vm, globals, "one");
            let two = function(&mut vm, globals, "two");
            let method = function(&mut vm, globals, "method");
            let class = get(&mut vm, globals, "C");
            let object = vm::call::call_value(&mut vm, class, &[], Value::NONE).expect("C()");
            for value in 0..WARMUP {
                assert_eq!(
                    call_repr(&mut vm, one, &[int(value)]),
                    format!("({value}, 2, 3)")
                );
                assert_eq!(
                    call_repr(&mut vm, two, &[int(value)]),
                    format!("({value}, 5, 3)")
                );
                assert_eq!(
                    invoke(&mut vm, method, &[object, int(value)], &[]).expect("method"),
                    int(value + 10)
                );
            }
            assert_forms(one, Op::CALL, Op::CALL_PY_EXACT, quicken);
            assert_forms(two, Op::CALL, Op::CALL_PY_EXACT, quicken);
            assert_forms(method, Op::CALL_METHOD, Op::CALL_METHOD_PY_EXACT, quicken);
            if quicken == Quicken::On {
                assert_eq!(call_stats(&vm).misses, 0);
            }
            run(&mut vm, globals, "new_defaults");
            for _ in 0..16 {
                assert_eq!(call_repr(&mut vm, one, &[int(1)]), "(1, 20, 30)");
                assert_eq!(call_repr(&mut vm, two, &[int(1)]), "(1, 5, 30)");
            }
            if quicken != Quicken::Off {
                assert!(call_stats(&vm).misses > 0);
            }
            run(&mut vm, globals, "new_code");
            for _ in 0..16 {
                assert_eq!(call_repr(&mut vm, one, &[int(1)]), "[1, 20, 30]");
            }
            run(&mut vm, globals, "no_defaults");
            for _ in 0..4 {
                assert_eq!(
                    invoke(&mut vm, one, &[int(1)], &[]).expect_err("missing"),
                    "TypeError: f() missing 2 required positional arguments: 'b' and 'c'"
                );
            }
            let deep = function(&mut vm, globals, "deep");
            assert_eq!(
                call_repr(&mut vm, deep, &[]),
                "'maximum recursion depth exceeded'"
            );
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

const RECEIVERS: &str = "\
class C:
    def __init__(self, k):
        self.k = k
    def m(self, x, y=1):
        return self.k + x + y
    def __call__(self, x):
        return self.k * x
class Holder:
    def __init__(self, f):
        self.f = f
def bound(o, x):
    f = o.m
    return f(x)
def held(h, x):
    return h.f(x)
def called(o, x):
    return o(x)
def shadow(o):
    o.__call__ = lambda x: 99
def triple(self, x):
    return self.k * x * 3
def new_call():
    C.__call__ = triple
class D:
    def rec(self, n):
        f = self.rec
        return f(n + 1)
def deep():
    return D().rec(0)
";

#[test]
fn bound_methods_and_callable_instances_push_their_frames_directly() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, RECEIVERS);
            let class = get(&mut vm, globals, "C");
            let holder_class = get(&mut vm, globals, "Holder");
            let object = vm::call::call_value(&mut vm, class, &[int(3)], Value::NONE).expect("C");
            let other = vm::call::call_value(&mut vm, class, &[int(5)], Value::NONE).expect("C");
            let held_callable =
                vm::call::call_value(&mut vm, holder_class, &[object], Value::NONE).expect("H");
            let bound = function(&mut vm, globals, "bound");
            let held = function(&mut vm, globals, "held");
            let called = function(&mut vm, globals, "called");
            for value in 0..WARMUP {
                // Two receivers: the plan guards the function, not the method object.
                assert_eq!(
                    invoke(&mut vm, bound, &[object, int(value)], &[]).expect("bound"),
                    int(value + 4)
                );
                assert_eq!(
                    invoke(&mut vm, bound, &[other, int(value)], &[]).expect("bound"),
                    int(value + 6)
                );
                assert_eq!(
                    invoke(&mut vm, held, &[held_callable, int(value)], &[]).expect("held"),
                    int(value * 3)
                );
                assert_eq!(
                    invoke(&mut vm, called, &[other, int(value)], &[]).expect("called"),
                    int(value * 5)
                );
            }
            assert_forms(bound, Op::CALL, Op::CALL_PY_EXACT, quicken);
            assert_forms(held, Op::CALL_METHOD, Op::CALL_METHOD_PY_EXACT, quicken);
            assert_forms(called, Op::CALL, Op::CALL_PY_EXACT, quicken);
            if quicken == Quicken::On {
                assert_eq!(call_stats(&vm).misses, 0);
            }
            // An instance attribute never shadows the type's `__call__`.
            let shadow = function(&mut vm, globals, "shadow");
            invoke(&mut vm, shadow, &[other], &[]).expect("shadow");
            assert_eq!(
                invoke(&mut vm, called, &[other, int(2)], &[]).expect("shadowed"),
                int(10)
            );
            // Rebinding the class attribute changes the type version: miss, then respecialise.
            run(&mut vm, globals, "new_call");
            for value in 0..16 {
                assert_eq!(
                    invoke(&mut vm, called, &[other, int(value)], &[]).expect("new __call__"),
                    int(value * 15)
                );
            }
            if quicken != Quicken::Off {
                assert!(call_stats(&vm).misses > 0);
            }
            // A plain function at the bound-method site: a miss, still the right result.
            let triple = get(&mut vm, globals, "triple");
            assert_eq!(
                invoke(&mut vm, called, &[triple, object], &[]).expect_err("arity"),
                "TypeError: triple() missing 1 required positional argument: 'x'"
            );
            let deep = function(&mut vm, globals, "deep");
            assert_eq!(
                invoke(&mut vm, deep, &[], &[]).expect_err("depth"),
                "RecursionError: maximum recursion depth exceeded"
            );
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

const KEYWORDS: &str = "\
def f(a, b, c=3, d=4):
    return (a, b, c, d)
def k1(x):
    return f(x, d=40, b=20)
def k2(x):
    return f(b=x, a=1)
def g(a, *, b):
    return (a, b)
def k3(x):
    return g(x, b=2)
def twice(x):
    return f(x, a=1)
def unknown(x):
    return f(x, 2, e=1)
def h(a, b, d=0, c=-1):
    return [a, b, c, d]
def no_defaults():
    f.__defaults__ = None
def new_code():
    f.__defaults__ = (0, -1)
    f.__code__ = h.__code__
";

#[test]
fn keyword_calls_use_the_cached_permutation_and_fall_back_exactly() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, KEYWORDS);
            let k1 = function(&mut vm, globals, "k1");
            let k2 = function(&mut vm, globals, "k2");
            let k3 = function(&mut vm, globals, "k3");
            for value in 0..WARMUP {
                assert_eq!(
                    call_repr(&mut vm, k1, &[int(value)]),
                    format!("({value}, 20, 3, 40)")
                );
                assert_eq!(
                    call_repr(&mut vm, k2, &[int(value)]),
                    format!("(1, {value}, 3, 4)")
                );
                assert_eq!(
                    call_repr(&mut vm, k3, &[int(value)]),
                    format!("({value}, 2)")
                );
            }
            assert_forms(k1, Op::CALL_KW, Op::CALL_KW_PY_EXACT, quicken);
            assert_forms(k2, Op::CALL_KW, Op::CALL_KW_PY_EXACT, quicken);
            // Keyword-only parameters keep the general binder.
            assert_forms(k3, Op::CALL_KW, Op::CALL_KW, quicken);
            for (name, message) in [
                (
                    "twice",
                    "TypeError: f() got multiple values for argument 'a'",
                ),
                (
                    "unknown",
                    "TypeError: f() got an unexpected keyword argument 'e'",
                ),
            ] {
                let caller = function(&mut vm, globals, name);
                for _ in 0..WARMUP {
                    assert_eq!(
                        invoke(&mut vm, caller, &[int(1)], &[]).expect_err(name),
                        message
                    );
                }
                assert_forms(caller, Op::CALL_KW, Op::CALL_KW, quicken);
            }
            run(&mut vm, globals, "new_code");
            for _ in 0..16 {
                assert_eq!(call_repr(&mut vm, k1, &[int(7)]), "[7, 20, -1, 40]");
                assert_eq!(call_repr(&mut vm, k2, &[int(7)]), "[1, 7, -1, 0]");
            }
            if quicken != Quicken::Off {
                assert!(call_stats(&vm).misses > 0);
            }
            run(&mut vm, globals, "no_defaults");
            for _ in 0..4 {
                assert_eq!(
                    invoke(&mut vm, k2, &[int(1)], &[]).expect_err("missing"),
                    "TypeError: f() missing 2 required positional arguments: 'd' and 'c'"
                );
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

const TYPES: &str = "\
ITEMS = [3, 1, 2]
def make(x):
    return (list(x), tuple(x), set(x), str(x), int(3.5), float(2), bool(x), dict(), range(3),
            ValueError('m'), StopIteration(), type(x))
def bad_int(x):
    return int(x)
def bad_list(x):
    return list(x)
def bad_range():
    return range()
class Sig(Exception):
    pass
def signal(x):
    return Sig(x)
def init(self, *args):
    self.tag = 1
def patch():
    Sig.__init__ = init
def describe(s):
    return (s.args, s.tag)
";

#[test]
fn builtin_type_calls_construct_directly_and_respecialise_on_class_changes() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, TYPES);
            let make = function(&mut vm, globals, "make");
            let signal = function(&mut vm, globals, "signal");
            let items = get(&mut vm, globals, "ITEMS");
            for _ in 0..WARMUP / 4 {
                assert_eq!(
                    call_repr(&mut vm, make, &[items]),
                    "([3, 1, 2], (3, 1, 2), {1, 2, 3}, '[3, 1, 2]', 3, 2.0, True, {}, \
                     range(0, 3), ValueError('m'), StopIteration(), <class 'list'>)"
                );
            }
            assert_forms(make, Op::CALL, Op::CALL_BUILTIN_TYPE, quicken);
            for (name, args, message) in [
                (
                    "bad_int",
                    vec![intern::intern_static(&mut vm.rt, "x").expect("x")],
                    "ValueError: invalid literal for int() with base 10: 'x'",
                ),
                (
                    "bad_list",
                    vec![int(1)],
                    "TypeError: 'int' object is not iterable",
                ),
                (
                    "bad_range",
                    vec![],
                    "TypeError: range expected at least 1 argument, got 0",
                ),
            ] {
                let caller = function(&mut vm, globals, name);
                for _ in 0..WARMUP / 4 {
                    assert_eq!(
                        invoke(&mut vm, caller, &args, &[]).expect_err(name),
                        message
                    );
                }
            }
            for value in 0..WARMUP / 4 {
                assert_eq!(
                    call_repr(&mut vm, signal, &[int(value)]),
                    format!("Sig({value})")
                );
            }
            assert_forms(signal, Op::CALL, Op::CALL_BUILTIN_TYPE, quicken);
            // A Python `__init__` assigned later changes the class version: the cached
            // constructor must not run without it.
            run(&mut vm, globals, "patch");
            let describe = function(&mut vm, globals, "describe");
            for _ in 0..16 {
                let instance = invoke(&mut vm, signal, &[int(5)], &[]).expect("patched");
                assert_eq!(
                    invoke(&mut vm, describe, &[instance], &[])
                        .map(|value| repr_of(&mut vm, value))
                        .expect("describe"),
                    "((5,), 1)"
                );
            }
            if quicken != Quicken::Off {
                assert!(call_stats(&vm).misses > 0);
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

const INIT_DEFAULTS: &str = "\
class V:
    def __init__(self, value=0, scale=2):
        self.value = value * scale
def make(x):
    return V(x).value
def empty():
    return V().value
def no_defaults():
    V.__init__.__defaults__ = None
";

#[test]
fn constructor_continuations_fill_init_defaults_without_the_binder() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, INIT_DEFAULTS);
            let make = function(&mut vm, globals, "make");
            let empty = function(&mut vm, globals, "empty");
            for value in 0..WARMUP {
                assert_eq!(
                    invoke(&mut vm, make, &[int(value)], &[]).expect("V(x)"),
                    int(value * 2)
                );
                assert_eq!(invoke(&mut vm, empty, &[], &[]).expect("V()"), int(0));
            }
            assert_forms(empty, Op::CALL, Op::CALL_NATIVE, quicken);
            run(&mut vm, globals, "no_defaults");
            for _ in 0..4 {
                assert_eq!(
                    invoke(&mut vm, empty, &[], &[]).expect_err("missing"),
                    "TypeError: V.__init__() missing 2 required positional arguments: 'value' \
                     and 'scale'"
                );
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

const MIXED: &str = "\
def call(f, x):
    return f(x)
def py(x):
    return [x]
";

#[test]
fn a_site_alternating_python_and_builtin_callees_ends_generic() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, MIXED);
            let caller = function(&mut vm, globals, "call");
            let py = get(&mut vm, globals, "py");
            let tuple_type = vm.rt.ty(BuiltinType::Tuple).value(&vm.rt);
            let empty = vm.rt.shared().consts.empty_tuple;
            for round in 0..12 {
                for value in 0..16 {
                    let result = if round % 2 == 0 {
                        call_repr(&mut vm, caller, &[py, int(value)])
                    } else {
                        call_repr(&mut vm, caller, &[tuple_type, empty])
                    };
                    let expected = if round % 2 == 0 {
                        format!("[{value}]")
                    } else {
                        "()".to_owned()
                    };
                    assert_eq!(result, expected);
                }
            }
            let stats = call_stats(&vm);
            match quicken {
                Quicken::On => {
                    assert!(stats.disabled > 0);
                    assert_forms(caller, Op::CALL, Op::CALL, quicken);
                }
                Quicken::Off => assert_eq!(stats.specialised, 0),
                Quicken::DeoptStress => assert_eq!(stats.disabled, 0),
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

const GENERATORS: &str = "\
ITEMS = [1, 2, 3]
def gen(n):
    i = 0
    while i < n:
        yield i
        i += 1
def collect(n):
    return list(gen(n))
def squares(items):
    return list(x * x for x in items)
def bad(n):
    return gen(n, 1)
def keyword(n):
    return list(gen(n=n))
";

/// The forms of `caller`'s `CALL` sites, in code order.
fn call_forms(caller: Gc<Function>) -> Vec<Op> {
    let code = caller.code();
    sites(code, Op::CALL)
        .into_iter()
        .map(|at| execution_op(code, at))
        .collect()
}

#[test]
fn generator_calls_create_their_generators_without_the_binder() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, GENERATORS);
            let collect = function(&mut vm, globals, "collect");
            let squares = function(&mut vm, globals, "squares");
            let keyword = function(&mut vm, globals, "keyword");
            let bad = function(&mut vm, globals, "bad");
            let items = get(&mut vm, globals, "ITEMS");
            for value in 0..WARMUP {
                let expected = match value % 4 {
                    0 => "[]",
                    1 => "[0]",
                    2 => "[0, 1]",
                    _ => "[0, 1, 2]",
                };
                assert_eq!(call_repr(&mut vm, collect, &[int(value % 4)]), expected);
                // A new generator-expression function per evaluation: no identity guard.
                assert_eq!(call_repr(&mut vm, squares, &[items]), "[1, 4, 9]");
                assert_eq!(call_repr(&mut vm, keyword, &[int(2)]), "[0, 1]");
            }
            match quicken {
                Quicken::On => {
                    assert_eq!(
                        call_forms(collect),
                        [Op::CALL_PY_EXACT, Op::CALL_BUILTIN_TYPE]
                    );
                    assert_eq!(
                        call_forms(squares),
                        [Op::CALL_PY_EXACT, Op::CALL_BUILTIN_TYPE]
                    );
                    // Keyword calls of a generator function keep the binder.
                    assert_forms(keyword, Op::CALL_KW, Op::CALL_KW, quicken);
                }
                Quicken::Off => assert_eq!(call_forms(collect), [Op::CALL, Op::CALL]),
                Quicken::DeoptStress => {}
            }
            // The wrong arity falls back to the binder and its CPython message.
            for _ in 0..4 {
                assert_eq!(
                    invoke(&mut vm, bad, &[int(1)], &[]).expect_err("arity"),
                    "TypeError: gen() takes 1 positional argument but 2 were given"
                );
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}
