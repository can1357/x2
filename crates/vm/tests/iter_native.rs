//! `ITER_NEXT_NATIVE`, generators feeding native consumers (`generator::consume`, and
//! `list::extend` of a generator through it) and the uninitialised generator image.
//! Expectations recorded with CPython 3.14.6.
//!
//! Budget: the quickening test runs 3 modes × 2 drivers without GC stress; the list test runs
//! the four driver/re-entry modes under GC stress on one small native-only program; the sink
//! test runs them without.

mod support;

use abi::{Ins, Op, Value};
use compiler::{CallSite, ExceptionEntry, IterSite};
use objects::container::{Consumed, GeneratorSink, SinkStep};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Rt, call as object_call, container, intern, string,
};
use support::{function_unit, int, invoke, make_function};
use vm::function::{self, Function};
use vm::generator::{self, AnyGen, GenState};
use vm::quicken::{self, SiteKind};
use vm::{Driver, Quicken, VmConfig, VmThread, call, source};

const QUICKEN_MODES: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];
const EXHAUSTED: Value = match Value::int(-999) {
    Some(value) => value,
    None => unreachable!(),
};

fn start(config: VmConfig) -> support::TestVm {
    let mut vm = support::start_vm(config);
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    let builtins = Gc::<Dict>::downcast(builtins).expect("dict");
    let key = string::from_str(&mut vm.rt, "range").expect("name");
    let value = vm.rt.ty(BuiltinType::Range).value(&vm.rt);
    dict::setitem(&mut vm.rt, builtins, key, value).expect("range binding");
    vm
}

/// Runs a module body and returns its globals.
fn run(vm: &mut VmThread, text: &str) -> Value {
    let unit = source::compile(
        vm,
        text.as_bytes(),
        "<iter_native>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let code = vm.load_code(&unit).expect("code");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "iter_native").expect("module name");
    let key = vm.rt.name(Name::DunderName);
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name binding");
    let key = vm.rt.name(Name::Builtins);
    dict::setitem(&mut vm.rt, namespace, key, builtins).expect("module builtins");
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    globals
}

fn binding(vm: &mut VmThread, globals: Value, name: &str) -> Value {
    let key = string::from_str(&mut vm.rt, name).expect("key");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(globals).expect("dict"),
        key,
    )
    .expect("binding")
}

/// `def next_item(iterator)`: one `ITER_NEXT` (core word at pc 2), returning the item or
/// -999 on exhaustion.
fn next_item(vm: &mut VmThread) -> Gc<Function> {
    let words = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::aj(Op::LOAD_SMALLINT, 1, -999),
        Ins::abc(Op::ITER_NEXT, 1, 0, 0),
        Ins::x_jump(1),
        Ins::ad(Op::RETURN, 1, 0),
        Ins::ad(Op::RETURN, 1, 0),
    ];
    let mut unit = function_unit("next_item", &["iterator"], words);
    unit.framesize = 9;
    unit.sites.iter = vec![IterSite::For];
    make_function(vm, &unit)
}

fn opcode(function: Gc<Function>, pc: u32) -> Op {
    // SAFETY: tests pass verified instruction PCs into their live functions' execution copies.
    unsafe { (*function.code().at(pc)).op().expect("opcode") }
}

const ITERABLES: &str = "
d = {'a': 1, 'b': 2}
dk = d
dv = d.values()
di = d.items()
s = {5}
b = b'hi'
r = range(2**50, 2**50 + 2)
";

#[test]
fn native_iterators_specialise_and_advance_like_the_canonical_form() {
    // (global, reprs of the items in order): dict key/value/item, set, bytes and big range
    // iterators, every one advanced through its native next body.
    let cases: [(&str, &[&str]); 6] = [
        ("dk", &["'a'", "'b'"]),
        ("dv", &["1", "2"]),
        ("di", &["('a', 1)", "('b', 2)"]),
        ("s", &["5"]),
        ("b", &["104", "105"]),
        ("r", &["1125899906842624", "1125899906842625"]),
    ];
    for mode in QUICKEN_MODES {
        for driver in [Driver::Match, Driver::Threaded] {
            let mut vm = start(VmConfig {
                quicken: mode,
                cache_stats: true,
                ..support::config(driver, false, false)
            });
            let globals = run(&mut vm, ITERABLES);
            let function = next_item(&mut vm);
            // The cold runs stay canonical: each takes the first key of a fresh iterator.
            let warm = binding(&mut vm, globals, "dk");
            for _ in 0..quicken::COLD {
                let iterator = container::iter(&mut vm.rt, warm).expect("iterator");
                let value = invoke(&mut vm, function, &[iterator], &[]).expect("cold run");
                assert_eq!(support::repr_of(&mut vm, value), "'a'", "{mode:?}");
                assert_eq!(opcode(function, 2), Op::ITER_NEXT, "{mode:?}");
            }
            for (name, expected) in cases {
                let iterable = binding(&mut vm, globals, name);
                let iterator = container::iter(&mut vm.rt, iterable).expect("iterator");
                for item in expected {
                    let value = invoke(&mut vm, function, &[iterator], &[])
                        .unwrap_or_else(|error| panic!("{name}: {error}"));
                    assert_eq!(support::repr_of(&mut vm, value), *item, "{name} {mode:?}");
                    if mode == Quicken::On {
                        assert_eq!(opcode(function, 2), Op::ITER_NEXT_NATIVE, "{name}");
                    }
                }
                for _ in 0..2 {
                    let value = invoke(&mut vm, function, &[iterator], &[]).expect("exhausted");
                    assert_eq!(value, EXHAUSTED, "{name} stays exhausted ({mode:?})");
                }
            }
            if mode == Quicken::On {
                // One canonical execution specialised the site; every later one hit.
                let stats =
                    vm.cache_stats().expect("counting driver").kinds[SiteKind::Iter as usize];
                assert_eq!(stats.specialised, 1);
                assert_eq!(stats.misses, 0);
                // A generator misses the guard and runs the canonical body: same result.
                let text = run(&mut vm, "def g():\n    yield 7\nit = g()\n");
                let generator = binding(&mut vm, text, "it");
                let value = invoke(&mut vm, function, &[generator], &[]).expect("generator");
                assert_eq!(value, int(7));
                let stats =
                    vm.cache_stats().expect("counting driver").kinds[SiteKind::Iter as usize];
                assert_eq!(stats.misses, 1);
            }
            if mode == Quicken::Off {
                assert_eq!(opcode(function, 2), Op::ITER_NEXT);
                let state = vm.cache_stats().expect("counting driver");
                assert_eq!(state.quickened_executions(SiteKind::Iter), 0);
            }
        }
    }
    // The counter value the canonical form checks before trying a Python `__next__` frame.
    assert_eq!(quicken::DISABLED, u16::MAX);
}

#[test]
fn dictionary_rows_fuse_across_unrelated_call_windows() {
    let mut vm = start(support::config(Driver::Match, false, false));
    let globals = run(
        &mut vm,
        "def hot(d, key_size):
    total = 0
    for k, v in d.items():
        total += k + v
    for k, v in d.items():
        total += key_size(k) + v
    return total
d = {0: 10, 1: 20, 2: 30, 3: 40}
del d[0]
del d[2]
hot(d, lambda k: k * 2)
answer = hot(d, lambda k: k * 2)
",
    );
    assert_eq!(binding(&mut vm, globals, "answer"), int(132));
    let hot = Gc::<Function>::exact(binding(&mut vm, globals, "hot")).expect("function");
    let fused = hot
        .code()
        .iter_sites()
        .iter()
        .filter(|site| site.fusion == 1)
        .count();
    assert_eq!(fused, 2, "both loops should omit the result tuple");
}

#[test]
fn dictionary_row_fusion_rejects_escaping_tuples() {
    let mut vm = start(support::config(Driver::Match, false, false));
    let globals = run(
        &mut vm,
        "view = {'a': 1, 'b': 2}.items()\ndef identity(x): return x\n",
    );
    let identity = binding(&mut vm, globals, "identity");
    let view = binding(&mut vm, globals, "view");

    // The item goes into a named slot or is read again explicitly after the UNPACK.
    let keep = |params: &[&str], dst: u8| {
        function_unit(
            "keep_row",
            params,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::ITER_NEXT, 1, 0, 0),
                Ins::x_jump(1),
                Ins::ad(Op::RETURN_NONE, 0, 0),
                Ins::abc(Op::UNPACK, 2, 1, 2),
                Ins::ad(Op::RETURN, dst, 0),
            ],
        )
    };
    let mut window = function_unit(
        "call_with_row",
        &["iterator", "identity"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::MOVE, 4, 1),
            Ins::abc(Op::ITER_NEXT, 6, 0, 0),
            Ins::x_jump(1),
            Ins::ad(Op::RETURN_NONE, 0, 0),
            Ins::abc(Op::UNPACK, 7, 6, 2),
            Ins::abc(Op::CALL, 9, 6, 1),
            Ins::x(0),
            Ins::ad(Op::RETURN, 9, 0),
        ],
    );
    window.sites.call.push(CallSite { kwnames: None });
    let mut handler = function_unit(
        "handler_reads_row",
        &["iterator"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::aj(Op::LOAD_SMALLINT, 4, 0),
            Ins::abc(Op::ITER_NEXT, 1, 0, 0),
            Ins::x_jump(1),
            Ins::ad(Op::RETURN_NONE, 0, 0),
            Ins::abc(Op::UNPACK, 2, 1, 2),
            Ins::abc(Op::TRUEDIVVV, 5, 4, 4),
            Ins::ad(Op::RETURN_NONE, 0, 0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    handler.exceptions.push(ExceptionEntry {
        start: 6,
        end: 7,
        target: 8,
        exc_dst: 6,
    });
    for (mut unit, extra, expected) in [
        (keep(&["iterator", "local"], 2), &[Value::NONE][..], "'b'"),
        (keep(&["iterator"], 1), &[][..], "('b', 2)"),
        (window, &[identity][..], "('b', 2)"),
        (handler, &[][..], "('b', 2)"),
    ] {
        unit.sites.iter.push(IterSite::For);
        let function = make_function(&mut vm, &unit);
        let iterator = container::iter(&mut vm.rt, view).expect("items iterator");
        let mut args = vec![iterator];
        args.extend_from_slice(extra);
        // The cold executions run canonically on fresh iterators, the next one quickens, and
        // the first quickened one must not skip the UNPACK.
        for _ in 0..quicken::COLD {
            let mut cold = vec![container::iter(&mut vm.rt, view).expect("items iterator")];
            cold.extend_from_slice(extra);
            invoke(&mut vm, function, &cold, &[]).expect("cold");
        }
        invoke(&mut vm, function, &args, &[]).expect("warm");
        let result = invoke(&mut vm, function, &args, &[]).expect("next row");
        assert_eq!(support::repr_of(&mut vm, result), expected);
        assert_eq!(function.code().iter_sites()[0].fusion, 2, "{}", unit.name);
    }
}

const GENERATORS: &str = "
def gen(n):
    i = 0
    while i < n:
        yield i * 2
        i += 1

def deleg(n):
    yield -1
    yield from gen(n)
    return 7

def failing():
    yield 1
    yield 1 // 0

def total(n):
    s = 0
    for v in gen(n):
        s += v
    return s

def nested(n):
    for v in gen(n):
        yield [v, v]

def mixed():
    yield 1
    yield 2
    yield 'x'
    yield 3
    yield 4
";

fn generator(vm: &mut VmThread, globals: Value, name: &str, args: &[Value]) -> Value {
    let function = binding(vm, globals, name);
    object_call::call(&mut vm.rt, function, args, Value::NONE)
        .unwrap_or_else(|_| panic!("{name}: {}", support::describe_pending(vm)))
}

fn drained(vm: &mut VmThread, prefix: &[Value], generator: Value) -> Result<String, String> {
    let target = list::from_slice(&mut vm.rt, prefix).expect("list");
    let list = Gc::<List>::exact(target).expect("list");
    let result = list::extend(&mut vm.rt, list, generator);
    let text = support::repr_of(vm, target);
    match result {
        Ok(()) => Ok(text),
        Err(_) => Err(format!("{text} {}", support::describe_pending(vm))),
    }
}

fn state(generator: Value) -> GenState {
    AnyGen::downcast(generator).expect("generator").state()
}

#[test]
fn generators_drain_into_lists_in_one_activation_under_gc_stress() {
    for (driver, reenter) in support::MODES {
        let mut vm = start(support::config(driver, reenter, true));
        let globals = run(&mut vm, GENERATORS);

        // list(gen(4)) == [0, 2, 4, 6], appended after the existing item.
        let g = generator(&mut vm, globals, "gen", &[int(4)]);
        assert_eq!(
            drained(&mut vm, &[int(9)], g).as_deref(),
            Ok("[9, 0, 2, 4, 6]")
        );
        assert_eq!(state(g), GenState::Finished);
        assert_eq!(drained(&mut vm, &[], g).as_deref(), Ok("[]"));

        // Delegation: the inner frame's yields reach the drained frame through SEND; the
        // return value is dropped, as list(deleg(3)) drops it.
        let g = generator(&mut vm, globals, "deleg", &[int(3)]);
        assert_eq!(drained(&mut vm, &[], g).as_deref(), Ok("[-1, 0, 2, 4]"));

        // A suspended generator continues where it is.
        let g = generator(&mut vm, globals, "gen", &[int(3)]);
        let first = container::next(&mut vm.rt, g).expect("next");
        assert_eq!(first, Some(int(0)));
        assert_eq!(state(g), GenState::Suspended);
        assert_eq!(drained(&mut vm, &[], g).as_deref(), Ok("[2, 4]"));

        // An error keeps what was appended before it and finishes the generator.
        let g = generator(&mut vm, globals, "failing", &[]);
        assert_eq!(
            drained(&mut vm, &[], g).as_deref().map_err(String::as_str),
            Err("[1] ZeroDivisionError: division by zero")
        );
        assert_eq!(state(g), GenState::Finished);

        // Items that are fresh heap objects survive the collections the appends cause.
        let g = generator(&mut vm, globals, "nested", &[int(3)]);
        assert_eq!(
            drained(&mut vm, &[], g).as_deref(),
            Ok("[[0, 0], [2, 2], [4, 4]]")
        );

        // A `for` loop over a generator (`ITER_NEXT_GEN`) is unaffected.
        let total = binding(&mut vm, globals, "total");
        let value = object_call::call(&mut vm.rt, total, &[int(5)], Value::NONE)
            .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
        assert_eq!(value, int(20));

        // Many short-lived generators: the uninitialised image is never traced.
        for n in 0..20 {
            let g = generator(&mut vm, globals, "gen", &[int(n % 4)]);
            let _ = container::next(&mut vm.rt, g).expect("next");
        }
    }
}

/// A consumer that sums immediate ints, declines anything else, and stops after `stop_at`
/// or raises at `fail_at`.
struct Summer {
    total: i64,
    taken: usize,
    stop_at: Option<i64>,
    fail_at: Option<i64>,
}

impl Summer {
    const fn new(stop_at: Option<i64>, fail_at: Option<i64>) -> Self {
        Self {
            total: 0,
            taken: 0,
            stop_at,
            fail_at,
        }
    }
}

impl GeneratorSink for Summer {
    fn accept(&mut self, rt: &mut Rt, item: Value) -> PyResult<SinkStep> {
        if !item.is_int() {
            return Ok(SinkStep::Decline);
        }
        let value = item.as_int();
        if Some(value) == self.fail_at {
            return Err(rt.raise(Exc::ValueError, "sink failed"));
        }
        self.taken += 1;
        self.total += value;
        if Some(value) == self.stop_at {
            return Ok(SinkStep::Stop);
        }
        Ok(SinkStep::Next)
    }
}

#[test]
fn generators_feed_sinks_that_stop_decline_or_raise_where_next_would() {
    for (driver, reenter) in support::MODES {
        let mut vm = start(support::config(driver, reenter, false));
        let globals = run(&mut vm, GENERATORS);

        // Declined: the generator is suspended at the declined item, which comes back; a
        // second run continues after it.
        let g = generator(&mut vm, globals, "mixed", &[]);
        let object = AnyGen::downcast(g).expect("generator");
        let mut sink = Summer::new(None, None);
        let outcome = generator::consume(&mut vm, object, &mut sink).expect("fed");
        let Ok(Consumed::Declined(item)) = outcome else {
            panic!("declined expected");
        };
        assert_eq!(support::repr_of(&mut vm, item), "'x'");
        assert_eq!((sink.total, sink.taken), (3, 2));
        assert_eq!(state(g), GenState::Suspended);
        let outcome = generator::consume(&mut vm, object, &mut sink).expect("fed");
        assert!(matches!(outcome, Ok(Consumed::Exhausted)));
        assert_eq!((sink.total, sink.taken), (10, 4));
        assert_eq!(state(g), GenState::Finished);
        let outcome = generator::consume(&mut vm, object, &mut sink).expect("fed");
        assert!(matches!(outcome, Ok(Consumed::Exhausted)));

        // Stopped: the item was taken; next() continues after it.
        let g = generator(&mut vm, globals, "mixed", &[]);
        let object = AnyGen::downcast(g).expect("generator");
        let mut sink = Summer::new(Some(2), None);
        let outcome = generator::consume(&mut vm, object, &mut sink).expect("fed");
        assert!(matches!(outcome, Ok(Consumed::Stopped)));
        assert_eq!((sink.total, sink.taken), (3, 2));
        let next = container::next(&mut vm.rt, g)
            .expect("next")
            .expect("an item");
        assert_eq!(support::repr_of(&mut vm, next), "'x'");

        // The sink raises: the error propagates and the item is consumed, the generator
        // suspended at it.
        let g = generator(&mut vm, globals, "gen", &[int(4)]);
        let object = AnyGen::downcast(g).expect("generator");
        let mut sink = Summer::new(None, Some(4));
        let outcome = generator::consume(&mut vm, object, &mut sink).expect("fed");
        assert!(outcome.is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "ValueError: sink failed"
        );
        assert_eq!(state(g), GenState::Suspended);
        assert_eq!(container::next(&mut vm.rt, g).expect("next"), Some(int(6)));

        // The generator raises: the error propagates and the generator is finished.
        let g = generator(&mut vm, globals, "failing", &[]);
        let object = AnyGen::downcast(g).expect("generator");
        let mut sink = Summer::new(None, None);
        let outcome = generator::consume(&mut vm, object, &mut sink).expect("fed");
        assert!(outcome.is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "ZeroDivisionError: division by zero"
        );
        assert_eq!(sink.total, 1);
        assert_eq!(state(g), GenState::Finished);

        // A running generator is not fed (its own `next()` raises `ValueError`); a coroutine
        // is never fed.
        let text = run(&mut vm, "async def co():\n    pass\nc = co()\n");
        let coroutine = binding(&mut vm, text, "c");
        let coroutine = AnyGen::downcast(coroutine).expect("coroutine");
        let mut sink = Summer::new(None, None);
        assert!(generator::consume(&mut vm, coroutine, &mut sink).is_none());
        generator::close(&mut vm, coroutine).expect("close");
    }
}
