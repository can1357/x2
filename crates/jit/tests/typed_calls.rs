//! Typed native calls (ADR 0184, jit-ir.md §6.3) end to end: loops calling `_x2.sig_*`
//! natives are recorded with one typed call per native call (its op chosen by the sig's
//! effects) and no `CALLG`, every trace verifies, and the compiled loops compute what the
//! interpreter computes.
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use abi::Value;
use jit::Engine;
use jit::ir::{CallId, IrBuf, IrOp, dump, verify};
use jit::record::{Finished, TraceRecorder};
use objects::dict::{self, Dict};
use objects::{Gc, Name, intern};
use vm::{Driver, Interpreter, VmConfig, VmThread, call, function};

#[vm::binding::native(py, pure, validate)]
fn checked_negate(x: i32) -> i32 {
    x.wrapping_neg()
}

const SOURCE: &str = "\
import _x2

def pure_calls(n):
    t = 0.0
    i = 0
    while i < n:
        t += _x2.sig_mix(i % 100 - 50, 7, -300, 60000, -70000, 4000000000, i * 0.1, 0.5)
        t += _x2.sig_i8(i * 37) + _x2.sig_u16(-i) + _x2.sig_f32(i * 0.1)
        t += _x2.sig_scale(i) + _x2.sig_unot(i) + _x2.sig_ptr(i)
        # sig_not(i < 0) is always true, so a trace records both calls on either parity.
        if _x2.sig_not(i < 0) and _x2.sig_bool(i):
            t += 1
        i += 1
    return t

def validated_ints(n, last):
    t = 0
    for i in range(n):
        try:
            t += checked_negate(i if i + 1 < n else last)
        except TypeError:
            return t, 'rejected'
    return t, 'accepted'

def counter(n):
    base = _x2.sig_count()
    t = 0
    i = 0
    while i < n:
        _x2.sig_bump(i)
        t += _x2.sig_count() - base
        i += 1
    return t

def checked(n, bad):
    t = 0
    i = 0
    try:
        while i < n:
            t += _x2.sig_checked(i if i != bad else -1)
            i += 1
    except ValueError:
        return t * 1000 + i
    return t * 1000 + i
";

/// The pending exception, as text.
fn pending(vm: &mut VmThread) -> String {
    let exception = vm.rt.take_exception();
    format!("{exception:?}")
}

/// An interpreter that ran [`SOURCE`], with an engine when `engine` is `Some(compiled)`.
struct Fixture {
    interpreter: Box<Interpreter>,
    globals: Value,
}

impl Fixture {
    fn start(engine: Option<bool>) -> Self {
        let config = VmConfig {
            driver: Driver::Threaded,
            jit: engine.is_some(),
            hot: engine.is_some(),
            jit_hotloop: 3,
            hash_seed: Some(0),
            native_stack_bytes: 1 << 20,
            stack_bytes: 1 << 20,
            ..VmConfig::default()
        };
        let mut interpreter =
            Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
        match engine {
            Some(true) => assert!(jit::install(vm), "an engine"),
            Some(false) => assert!(jit::engine::install_without_backend(vm), "an engine"),
            None => {}
        }
        let unit = vm::source::compile(
            vm,
            SOURCE.as_bytes(),
            "<typed_calls>",
            &compiler::Options::default(),
        )
        .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
        let code = vm.load_code(&unit).expect("load");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = vm.rt.name(Name::DunderName);
        let name = intern::intern_static(&mut vm.rt, "__typed_calls__").expect("name");
        dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
        let key = intern::intern_static(&mut vm.rt, "checked_negate").expect("native name");
        let negate = objects::descr::new_native_function(&mut vm.rt, &checked_negate::PY, Value::NONE)
            .expect("native function");
        dict::setitem(&mut vm.rt, namespace, key, negate).expect("native binding");
        let builtins = vm.builtins();
        let module = function::new(vm, code, globals, builtins).expect("module function");
        call::run_with_locals(vm, module, globals)
            .unwrap_or_else(|_| panic!("run: {}", pending(vm)));
        let mut fixture = Self {
            interpreter,
            globals,
        };
        if engine == Some(false) {
            fixture.recorder().take_finished();
        }
        fixture
    }

    /// Calls the module function `name` with `args`.
    fn call(&mut self, name: &'static str, args: &[Value]) -> Value {
        let vm = self.interpreter.main_context_mut();
        let namespace = Gc::<Dict>::downcast(self.globals).expect("dict");
        let key = intern::intern_static(&mut vm.rt, name).expect("key");
        let function = dict::lookup(&mut vm.rt, namespace, key)
            .expect("lookup")
            .expect("defined");
        call::call_python(vm, function, args, Value::NONE)
            .unwrap_or_else(|_| panic!("{name}: {}", pending(vm)))
    }

    /// The engine's recorder.
    fn recorder(&mut self) -> &TraceRecorder {
        // SAFETY: the interpreter, and so its engine, lives as long as the fixture.
        let engine = unsafe { Engine::of(self.interpreter.main_context_mut()) }
            .expect("an engine is registered");
        engine
            .compiler()
            .expect("the recorder is registered")
            .as_any()
            .downcast_ref::<TraceRecorder>()
            .expect("the compiler is the trace recorder")
    }

    /// Runs `name(args)` and returns the traces the recorder finished meanwhile.
    fn record(&mut self, name: &'static str, args: &[Value]) -> Vec<Finished> {
        self.call(name, args);
        self.recorder().take_finished()
    }
}

/// An immediate int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("immediate")
}

/// The typed native calls of `buf`: each one's native name and call op.
fn native_calls(buf: &IrBuf) -> Vec<(&'static str, IrOp)> {
    buf.inst_refs()
        .filter(|&r| buf.op(r).is_call())
        .filter_map(|r| {
            let id = CallId(buf.ins(r).op2);
            jit::helpers::is_native(id).then(|| (jit::helpers::info(id).name, buf.op(r)))
        })
        .collect()
}

/// The first root trace of `traces`, each one verified and its dump read back whole (a typed
/// call is `call:N:name`), with no `CALLG`.
fn loop_trace(traces: &[Finished]) -> &Finished {
    for trace in traces {
        let text = dump::dump(&trace.ir);
        verify::verify(&trace.ir, Some(jit::helpers::table()))
            .unwrap_or_else(|error| panic!("verify: {error:?}\n{text}"));
        let parsed = jit::ir::parse::parse(&text)
            .unwrap_or_else(|error| panic!("parse: {error:?}\n{text}"));
        assert_eq!(dump::dump(&parsed), text, "dump and parse round trip");
    }
    let trace = traces.first().expect("the loop was recorded");
    assert!(
        trace.ir.inst_refs().all(|r| trace.ir.op(r) != IrOp::CALLG),
        "no interpreter step:\n{}",
        dump::dump(&trace.ir)
    );
    trace
}

#[test]
fn pure_natives_become_shared_typed_calls() {
    let mut fixture = Fixture::start(Some(false));
    let traces = fixture.record("pure_calls", &[int(200)]);
    let trace = loop_trace(&traces);
    let calls = native_calls(&trace.ir);
    for name in [
        "sig_mix", "sig_i8", "sig_u16", "sig_f32", "sig_scale", "sig_unot", "sig_ptr", "sig_bool",
        "sig_not",
    ] {
        assert!(
            calls.contains(&(name, IrOp::CALLN)),
            "{name} is a pure typed call: {calls:?}\n{}",
            dump::dump(&trace.ir)
        );
    }
}

#[test]
fn generated_integer_entry_stays_unboxed_and_rejects_integral_python_floats() {
    let mut recorder = Fixture::start(Some(false));
    let traces = recorder.record("validated_ints", &[int(1000), int(999)]);
    assert!(traces.iter().any(|trace|
        native_calls(&trace.ir).contains(&("checked_negate", IrOp::CALLN))
    ), "expected a typed integer call, not a generic native step");

    for engine in [None, Some(true)] {
        let mut fixture = Fixture::start(engine);
        for (last, label) in [(int(2), "accepted"), (Value::from_f64(2.0), "rejected")] {
            let result = fixture.call("validated_ints", &[int(1000), last]);
            let pair = Gc::<objects::tuple::Tuple>::exact(result).expect("result tuple");
            let [total, outcome] = objects::tuple::as_slice(&pair) else { panic!("result pair") };
            let adjustment = if label == "accepted" { 2 } else { 0 };
            assert_eq!(total.as_int(), -(998 * 999 / 2) - adjustment);
            assert_eq!(Gc::<objects::string::Str>::exact(*outcome).unwrap().to_string(), label);
        }
    }
}

#[test]
fn reads_and_writes_keep_their_order() {
    let mut fixture = Fixture::start(Some(false));
    let traces = fixture.record("counter", &[int(200)]);
    let trace = loop_trace(&traces);
    let calls = native_calls(&trace.ir);
    assert!(calls.contains(&("sig_bump", IrOp::CALLS)), "{calls:?}");
    assert!(calls.contains(&("sig_count", IrOp::CALLL)), "{calls:?}");
    // The read after each write stays in the loop body: one per iteration copy.
    if trace.loop_error.is_none() {
        let reads = calls.iter().filter(|call| call.0 == "sig_count").count();
        assert!(reads >= 2, "the read is redone after the write: {calls:?}");
    }
}

#[test]
fn a_raising_native_is_an_allocating_call_with_its_check() {
    let mut fixture = Fixture::start(Some(false));
    let traces = fixture.record("checked", &[int(200), int(-5)]);
    let trace = loop_trace(&traces);
    let ir = &trace.ir;
    let call = ir
        .inst_refs()
        .find(|&r| ir.op(r).is_call() && jit::helpers::is_native(CallId(ir.ins(r).op2)))
        .expect("a typed call");
    assert_eq!(ir.op(call), IrOp::CALLA, "{}", dump::dump(ir));
    let next = jit::ir::IrRef(call.0 + 1);
    assert_eq!(ir.op(next), IrOp::ERRCHK, "{}", dump::dump(ir));
}

#[test]
fn compiled_typed_calls_compute_what_the_interpreter_computes() {
    let runs: [(&str, &[Value]); 4] = [
        ("pure_calls", &[int(3000)]),
        ("counter", &[int(3000)]),
        ("checked", &[int(3000), int(2500)]),
        ("checked", &[int(3000), int(-1)]),
    ];
    let mut interpreted = Fixture::start(None);
    let mut compiled = Fixture::start(Some(true));
    for (name, args) in runs {
        let expected = interpreted.call(name, args);
        let got = compiled.call(name, args);
        assert_eq!(got.to_bits(), expected.to_bits(), "{name}{args:?}");
    }
    let counted: i64 = (0..3000).map(|i: i64| i * (i + 1) / 2).sum();
    assert_eq!(interpreted.call("counter", &[int(3000)]).as_int(), counted);
}
