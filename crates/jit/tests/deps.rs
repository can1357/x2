//! Trace dependencies end to end (docs/contracts/jit.md §16, ADR 0085): real recordings
//! that rely on a class, a module's keys or a builtin, which then change in the middle of the
//! hot loop (from the loop, from a callee, from a finalizer); every result must be the
//! interpreter's, and the engine must invalidate the traces that relied on them.
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use abi::Value;
use jit::Engine;
use objects::dict::{self, Dict};
use objects::{Gc, Name, intern};
use vm::{Driver, Interpreter, VmConfig, VmThread, call, coro, function};

/// Stack of the thread the tests run on: debug builds of the recorder, the optimiser and
/// the assembler nest deeper than a test thread's default stack.
const DEEP_STACK: usize = 64 << 20;

/// Runs `test` on a thread with [`DEEP_STACK`], propagating its panic.
fn deep(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(DEEP_STACK)
        .spawn(test)
        .expect("test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// The JIT on with real recordings (a loop threshold of 3), deterministic timing.
fn config(driver: Driver) -> VmConfig {
    VmConfig {
        driver,
        jit: true,
        hot: true,
        jit_hotloop: 3,
        hash_seed: Some(0),
        native_stack_bytes: DEEP_STACK / 4,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    }
}

/// The pending exception as `Debug` text.
fn pending(vm: &mut VmThread) -> String {
    format!("{:?}", vm.rt.take_exception())
}

/// An interpreter with builtins and an engine, after running a module.
struct Fixture {
    /// The interpreter.
    interpreter: Box<Interpreter>,
    /// The module's globals.
    globals: Value,
}

impl Fixture {
    /// Starts an interpreter for `config`, registers its engine and runs `source`.
    fn run(config: VmConfig, source: &str) -> Self {
        let mut interpreter =
            Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        vm::callables::install(vm).expect("callable attributes");
        coro::install(vm).expect("resumable protocols");
        vm::modules::install(vm).expect("module attributes");
        vm::class::install(vm).expect("class protocols");
        builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
        assert!(jit::install(vm), "the configuration asks for an engine");
        let unit = vm::source::compile(
            vm,
            source.as_bytes(),
            "<deps>",
            &compiler::Options::default(),
        )
        .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
        let code = vm.load_code(&unit).expect("load");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = vm.rt.name(Name::DunderName);
        let name = intern::intern_static(&mut vm.rt, "__deps_test__").expect("name");
        dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
        let builtins = vm.builtins();
        let module = function::new(vm, code, globals, builtins).expect("module function");
        call::run_with_locals(vm, module, globals)
            .unwrap_or_else(|_| panic!("run: {}", pending(vm)));
        Self {
            interpreter,
            globals,
        }
    }

    /// The module global `name`, an int.
    fn int(&mut self, name: &'static str) -> i64 {
        let namespace = Gc::<Dict>::downcast(self.globals).expect("dict");
        let key =
            intern::intern_static(&mut self.interpreter.main_context_mut().rt, name).expect("key");
        let value = dict::lookup(&mut self.interpreter.main_context_mut().rt, namespace, key)
            .expect("lookup")
            .expect("defined");
        assert!(value.is_int(), "{name} is an int");
        value.as_int()
    }

    /// The engine's event counters.
    fn stats(&mut self) -> jit::engine::Stats {
        // SAFETY: the fixture keeps the interpreter (and its engine) alive.
        unsafe { Engine::of(self.interpreter.main_context_mut()) }
            .expect("an engine is registered")
            .stats()
    }
}

/// A method replaced from the loop body, and a module key added from the loop while an entry
/// trace reads a global through the module's keys (results from the oracle).
const MUTATIONS: &str = "\
class C:
    def get(self):
        return 1

def two(self):
    return 2

def run(n):
    c = C()
    total = 0
    for i in range(n):
        total += c.get()
        if i == n // 2:
            C.get = two
    return total

def g(x):
    return x + 1

def f(x):
    return g(x)

def calls(n):
    t = 0
    for i in range(n):
        t += f(i)
        if i == n // 2:
            globals()['fresh_key'] = i
            globals()['g'] = lambda x: x + 2
    return t

total = run(2000)
called = calls(2000)
";

#[test]
fn changes_from_the_loop_invalidate_the_traces_that_rely_on_them() {
    deep(|| {
        for driver in [Driver::Threaded, Driver::Match] {
            let mut fixture = Fixture::run(config(driver), MUTATIONS);
            assert_eq!(fixture.int("total"), 2999, "{driver:?}");
            assert_eq!(fixture.int("called"), 2_001_999, "{driver:?}");
            // `f`'s entry trace reads `g` through the module's keys, which the new key
            // changes.
            let stats = fixture.stats();
            assert!(stats.installed >= 2, "{stats:?}");
            assert!(stats.invalidated >= 1, "{stats:?}");
        }
    });
}

/// A finalizer (run by the poll service after an explicit collection, wherever the loop is
/// then) replaces the method the loop calls: an iteration that saw the finalizer's flag
/// before the call must see the new method.
const FINALIZER: &str = "\
import gc

class C:
    def get(self):
        return 1

swapped = False

class Trigger:
    def __init__(self):
        self.me = self
    def __del__(self):
        global swapped
        C.get = lambda self: 2
        swapped = True

def run(n):
    c = C()
    bad = 0
    total = 0
    for i in range(n):
        seen = swapped
        v = c.get()
        if seen and v != 2:
            bad += 1
        total += v
        if i == n // 2:
            Trigger()
            gc.collect()
    return bad, total

bad, total = run(3000)
done = 1 if swapped else 0
";

#[test]
fn a_finalizer_that_changes_a_class_mid_loop_is_seen_by_the_trace() {
    deep(|| {
        let mut fixture = Fixture::run(config(Driver::Threaded), FINALIZER);
        assert_eq!(fixture.int("bad"), 0);
        assert_eq!(fixture.int("done"), 1, "the finalizer ran");
        let total = fixture.int("total");
        assert!((3001..6000).contains(&total), "total {total}");
        let stats = fixture.stats();
        assert!(stats.installed >= 1, "{stats:?}");
    });
}

/// A builtin replaced in the builtins module and a function's defaults replaced, each by a
/// callee of the hot loop (results from the oracle).
const CALLEES: &str = "\
import builtins

real_abs = builtins.abs

def swap_abs():
    builtins.abs = lambda x: 100

def step(x, by=1):
    return x + by

def new_defaults():
    step.__defaults__ = (5,)

def run(n):
    total = 0
    for i in range(n):
        total += abs(-2) + step(0)
        if i == 600:
            swap_abs()
        if i == 900:
            new_defaults()
    builtins.abs = real_abs
    return total

total = run(2000)
";

#[test]
fn changes_from_a_callee_are_seen_after_the_call() {
    deep(|| {
        let mut fixture = Fixture::run(config(Driver::Threaded), CALLEES);
        assert_eq!(fixture.int("total"), 147_498);
    });
}

/// A loop root that inlines `f` depends on `f`'s version (its code) instead of guarding it
/// per call; a callee the loop calls assigns `f.__code__` halfway (results from the oracle).
const CODE_SWAP: &str = "\
def f(x):
    return x + 1

def g(x):
    return x * 3

def swap():
    f.__code__ = g.__code__

def run(n):
    total = 0
    for i in range(n):
        total += f(i)
        if i == n // 2:
            swap()
    return total

total = run(2000)
";

#[test]
fn a_loop_root_depends_on_an_inlined_functions_code() {
    deep(|| {
        let mut fixture = Fixture::run(config(Driver::Threaded), CODE_SWAP);
        assert_eq!(fixture.int("total"), 4_997_001);
        let stats = fixture.stats();
        assert!(stats.installed >= 1, "{stats:?}");
        assert!(stats.invalidated >= 1, "{stats:?}");
    });
}
