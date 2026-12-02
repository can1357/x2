//! Call-site quickening preserves binding, frame and descriptor semantics in every mode.

mod support;

use abi::{Ins, Op, Value};
use compiler::{CallSite, CodeFlags, ConstIdx, Constant, NameIdx};
use objects::dict::{self, Dict};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, descr, intern, tuple,
};
use support::{
    MODES, config, describe_pending, function_unit, int, invoke, make_function, repr_of, set,
    start_vm as start,
};
use vm::code::Code;
use vm::function::{self, Function, FunctionField};
use vm::quicken::SiteKind;
use vm::{Quicken, VmThread, call, callables, class};

const QUICKEN_MODES: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];
const WARMUP: i64 = 256;

#[derive(Clone, Copy)]
enum Width {
    Narrow,
    Wide,
}

fn interpreter(driver: vm::Driver, step: bool, quicken: Quicken) -> support::TestVm {
    let mut settings = config(driver, step, true);
    settings.quicken = quicken;
    settings.cache_stats = true;
    start(settings)
}

fn identity(vm: &mut VmThread) -> Gc<Function> {
    make_function(
        vm,
        &function_unit(
            "identity",
            &["x"],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
        ),
    )
}

fn caller(vm: &mut VmThread, op: Op, width: Width) -> (Gc<Function>, usize) {
    let window = match width {
        Width::Narrow => 8,
        Width::Wide => 300,
    };
    let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
    match width {
        Width::Narrow => {
            words.push(Ins::ad(Op::MOVE, (window - 2) as u8, 0));
            words.push(Ins::ad(Op::MOVE, window as u8, 1));
        }
        Width::Wide => {
            words.extend(Ins::wide_ad(Op::MOVE, (window - 2) as u16, 0));
            words.extend(Ins::wide_ad(Op::MOVE, window as u16, 1));
        }
    }
    let at = words.len();
    match width {
        Width::Narrow => words.push(Ins::abc(op, 0, window as u8, 1)),
        Width::Wide => words.extend(Ins::wide_abc(op, 0, window as u16, 1)),
    }
    words.extend([Ins::x(0), Ins::ad(Op::RETURN, 0, 0)]);
    let mut unit = function_unit("caller", &["f", "x"], words);
    unit.framesize = window + 2;
    unit.sites.call.push(CallSite { kwnames: None });
    if op == Op::CALL_KW {
        unit.consts
            .push(Constant::KwNames([NameIdx::new(1)].into()));
        unit.sites.call[0].kwnames = Some(ConstIdx::new(0));
    }
    (make_function(vm, &unit), at)
}

fn execution_op(code: Gc<Code>, at: usize) -> Op {
    // SAFETY: at is an instruction start of this live, verified code object.
    let first = unsafe { code.words().add(at).read() };
    if first.op() == Some(Op::WIDE) {
        // SAFETY: the verifier requires a core word after WIDE.
        unsafe { code.words().add(at + 1).read().op().expect("opcode") }
    } else {
        first.op().expect("opcode")
    }
}

fn assert_mode(vm: &VmThread, quicken: Quicken, step: bool) {
    let stats = vm.cache_stats().expect("stats enabled");
    let calls = &stats.kinds[SiteKind::Call as usize];
    match quicken {
        Quicken::Off => {
            assert_eq!(calls.specialised, 0);
            assert_eq!(calls.misses, 0);
            assert_eq!(stats.quickened_executions(SiteKind::Call), 0);
        }
        Quicken::On => {
            assert!(calls.specialised > 0);
            if !step {
                let executions = stats.quickened_executions(SiteKind::Call);
                assert!(executions > 0);
                assert!((executions - calls.misses) * 10 >= executions * 9);
            }
        }
        Quicken::DeoptStress => {
            assert!(calls.specialised > 0);
            assert!(calls.despecialised <= calls.misses);
            assert_eq!(calls.disabled, 0);
        }
    }
    if step {
        assert_eq!(stats.quickened_executions(SiteKind::Call), 0);
    }
}

#[test]
fn exact_python_calls_quicken_with_narrow_and_wide_operands() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            for width in [Width::Narrow, Width::Wide] {
                let mut vm = interpreter(driver, step, quicken);
                let function = identity(&mut vm);
                let target = function.value(&vm.rt);
                let (caller, at) = caller(&mut vm, Op::CALL, width);
                let canonical = caller.code().canon().to_vec();
                for value in 0..WARMUP {
                    assert_eq!(
                        invoke(&mut vm, caller, &[target, int(value)], &[]).expect("call"),
                        int(value)
                    );
                }
                if quicken == Quicken::On {
                    assert_eq!(execution_op(caller.code(), at), Op::CALL_PY_EXACT);
                    assert_eq!(caller.code().call_sites()[0].cached, target);
                    assert_eq!(caller.code().call_sites()[0].version, function.version());
                } else if quicken == Quicken::Off {
                    assert_eq!(execution_op(caller.code(), at), Op::CALL);
                }
                assert_eq!(caller.code().canon(), canonical);
                assert_eq!(vm.rt.th.depth, 0);
                assert_mode(&vm, quicken, step);
            }
        }
    }
}

fn increment(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    if value.is_int() && value.as_int() < 0 {
        return Err(rt.raise(Exc::ValueError, "negative"));
    }
    objects::number::binary_op(rt, objects::BinOp::Add, value, int(1))
}

fn increment_two(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    objects::number::binary_op(rt, objects::BinOp::Add, value, int(2))
}

static INCREMENT: MethodDef = MethodDef::method("increment", NativeFn::OneArg(increment));
static INCREMENT_TWO: MethodDef =
    MethodDef::method("increment_two", NativeFn::OneArg(increment_two));

#[test]
fn native_identity_guards_preserve_results_errors_and_stats() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let target =
                descr::new_native_function(&mut vm.rt, &INCREMENT, Value::NONE).expect("native");
            let (caller, at) = caller(&mut vm, Op::CALL, Width::Narrow);
            for value in 0..WARMUP {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, int(value)], &[]).expect("native call"),
                    int(value + 1)
                );
            }
            if quicken == Quicken::On {
                assert_eq!(execution_op(caller.code(), at), Op::CALL_NATIVE);
            }
            assert_mode(&vm, quicken, step);
            assert_eq!(
                invoke(&mut vm, caller, &[target, int(-1)], &[]).expect_err("native error"),
                "ValueError: negative"
            );
            assert_eq!(vm.rt.th.depth, 0);
            let replacement = descr::new_native_function(&mut vm.rt, &INCREMENT_TWO, Value::NONE)
                .expect("replacement native");
            for value in 0..32 {
                assert_eq!(
                    invoke(&mut vm, caller, &[replacement, int(value)], &[])
                        .expect("replacement call"),
                    int(value + 2)
                );
            }
            if quicken == Quicken::On {
                let stats = &vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize];
                assert!(stats.misses >= 8);
                assert!(stats.despecialised > 0);
                assert_eq!(caller.code().call_sites()[0].cached, replacement);
            }
        }
    }
}

#[test]
fn changed_defaults_and_code_invalidate_the_exact_signature_guard() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let function = identity(&mut vm);
            let target = function.value(&vm.rt);
            let (caller, _) = caller(&mut vm, Op::CALL, Width::Narrow);
            for _ in 0..WARMUP {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, int(7)], &[]).expect("warm"),
                    int(7)
                );
            }
            let defaults = tuple::from_slice(&mut vm.rt, &[int(99)]).expect("defaults");
            set(&mut vm, function, FunctionField::Defaults, defaults);
            for _ in 0..16 {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, int(7)], &[]).expect("defaults changed"),
                    int(7)
                );
            }
            set(&mut vm, function, FunctionField::Defaults, Value::NONE);
            for _ in 0..WARMUP {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, int(7)], &[])
                        .expect("rewarm before code change"),
                    int(7)
                );
            }
            let misses_before_code =
                vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].misses;
            let mut unit = function_unit(
                "with_keywords",
                &["x", "kwargs"],
                vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 1, 0)],
            );
            unit.argcount = 1;
            unit.flags |= CodeFlags::VARKEYWORDS;
            let replacement = vm.load_code(&unit).expect("replacement code");
            function::set_code(&mut vm, function, replacement).expect("replace");
            for _ in 0..32 {
                let result =
                    invoke(&mut vm, caller, &[target, int(7)], &[]).expect("new kwargs binder");
                assert_eq!(repr_of(&mut vm, result), "{}");
            }
            if quicken != Quicken::Off {
                assert!(
                    vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].misses
                        > misses_before_code
                );
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn keyword_calls_quicken_to_the_keyword_form_never_the_positional_one() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let target = identity(&mut vm).value(&vm.rt);
            let (caller, at) = caller(&mut vm, Op::CALL_KW, Width::Wide);
            for value in 0..64 {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, int(value)], &[]).expect("x keyword"),
                    int(value)
                );
            }
            let op = execution_op(caller.code(), at);
            let specialised =
                vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].specialised;
            match quicken {
                Quicken::On => {
                    assert_eq!(op, Op::CALL_KW_PY_EXACT);
                    assert!(specialised > 0);
                }
                Quicken::Off => {
                    assert_eq!(op, Op::CALL_KW);
                    assert_eq!(specialised, 0);
                }
                Quicken::DeoptStress => {
                    assert!(matches!(op, Op::CALL_KW | Op::CALL_KW_PY_EXACT), "{op:?}");
                }
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn expanded_keywords_appearing_later_keep_the_general_binder() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let target = identity(&mut vm).value(&vm.rt);
            let mut unit = function_unit(
                "expanded",
                &["f", "args", "kwargs"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::ad(Op::MOVE, 6, 0),
                    Ins::ad(Op::MOVE, 8, 1),
                    Ins::ad(Op::MOVE, 9, 2),
                    Ins::abc(Op::CALL_EX, 0, 8, 8),
                    Ins::x(0),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            );
            unit.sites.call.push(CallSite { kwnames: None });
            let caller = make_function(&mut vm, &unit);
            let positional = tuple::from_slice(&mut vm.rt, &[int(42)]).expect("positional pack");
            for _ in 0..64 {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, positional, Value::NONE], &[])
                        .expect("no keywords"),
                    int(42)
                );
            }
            let positional = vm.rt.shared().consts.empty_tuple;
            let keywords = dict::new(&mut vm.rt).expect("keyword pack");
            dict_set(&mut vm, keywords, "x", int(99));
            for _ in 0..64 {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, positional, keywords], &[])
                        .expect("keywords appear"),
                    int(99)
                );
            }
            assert_eq!(execution_op(caller.code(), 4), Op::CALL_EX);
            assert_eq!(
                vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].specialised,
                0
            );
        }
    }
}

#[test]
fn polymorphic_exact_arity_calls_keep_hitting_and_keep_deoptimizing_under_stress() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let first = identity(&mut vm).value(&vm.rt);
            let second = make_function(
                &mut vm,
                &function_unit(
                    "add_one",
                    &["x"],
                    vec![
                        Ins::ad(Op::ENTER, 0, 0),
                        Ins::aj(Op::LOAD_SMALLINT, 1, 1),
                        Ins::abc(Op::ADDVV, 0, 0, 1),
                        Ins::ad(Op::RETURN, 0, 0),
                    ],
                ),
            )
            .value(&vm.rt);
            let (caller, at) = caller(&mut vm, Op::CALL, Width::Narrow);
            for round in 0..12 {
                let target = if round % 2 == 0 { first } else { second };
                for value in 0..32 {
                    assert_eq!(
                        invoke(&mut vm, caller, &[target, int(value)], &[])
                            .expect("polymorphic call"),
                        int(value + round % 2)
                    );
                }
            }
            let stats = &vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize];
            match quicken {
                Quicken::On => {
                    // Any exact function of the window's arity hits CALL_PY_EXACT, whatever
                    // the cached identity (the canonical inline path's own condition).
                    assert_eq!(stats.misses, 0);
                    assert_eq!(stats.disabled, 0);
                    assert_eq!(execution_op(caller.code(), at), Op::CALL_PY_EXACT);
                }
                Quicken::Off => {
                    assert_eq!(stats.specialised, 0);
                    assert_eq!(stats.misses, 0);
                }
                Quicken::DeoptStress => {
                    // Alternating callees of the window's arity are hits, not misses, so the
                    // site deoptimizes only when the seeded coin poisoned its version (a
                    // POISON version fails every branch of the guard); otherwise it stays
                    // quickened. Either way the results above were right and it never gives up.
                    assert!(stats.specialised > 0);
                    assert!(
                        stats.misses > 0 || execution_op(caller.code(), at) == Op::CALL_PY_EXACT
                    );
                    assert_eq!(stats.misses > 0, stats.despecialised > 0);
                    assert_eq!(stats.disabled, 0);
                }
            }
        }
    }
}

#[test]
fn a_quickened_native_error_is_attributed_to_the_call_not_its_x_word() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let target =
                descr::new_native_function(&mut vm.rt, &INCREMENT, Value::NONE).expect("native");
            let mut unit = function_unit(
                "native_error_caller",
                &["f", "x"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::ad(Op::MOVE, 6, 0),
                    Ins::ad(Op::MOVE, 8, 1),
                    Ins::abc(Op::CALL, 0, 8, 1),
                    Ins::x(0),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            );
            unit.sites.call.push(CallSite { kwnames: None });
            unit.positions = [(0, 10), (3, 77), (5, 99)]
                .into_iter()
                .map(|(pc, line)| compiler::PositionEntry {
                    pc,
                    location: compiler::Location::line(line),
                })
                .collect();
            let caller = make_function(&mut vm, &unit);
            for value in 0..WARMUP {
                assert_eq!(
                    invoke(&mut vm, caller, &[target, int(value)], &[]).expect("warm"),
                    int(value + 1)
                );
            }
            let callable = caller.value(&vm.rt);
            assert!(call::call_python(&mut vm, callable, &[target, int(-1)], Value::NONE).is_err());
            let exception = vm.rt.take_exception();
            let traceback =
                vm::traceback::exception_field(&mut vm.rt, exception, objects::Name::Traceback)
                    .expect("traceback");
            assert_eq!(attr(&mut vm, traceback, "tb_lineno"), int(77));
            assert_eq!(attr(&mut vm, traceback, "tb_lasti"), int(6));
            assert_eq!(attr(&mut vm, traceback, "tb_next"), Value::NONE);
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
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

fn source(vm: &mut VmThread, text: &str) -> Value {
    callables::install(vm).expect("attributes");
    class::install(vm).expect("super");
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    for (name, builtin) in [
        ("object", BuiltinType::Object),
        ("type", BuiltinType::Type),
        ("ValueError", BuiltinType::ValueError),
        ("TypeError", BuiltinType::TypeError),
    ] {
        let value = vm.rt.ty(builtin).value(&vm.rt);
        dict_set(vm, builtins, name, value);
    }
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build class");
    dict_set(vm, builtins, "__build_class__", build);
    let globals = dict::new(&mut vm.rt).expect("globals");
    let name = intern::intern_static(&mut vm.rt, "cachetest").expect("module name");
    dict_set(vm, globals, "__name__", name);
    let unit = vm::source::compile(
        vm,
        text.as_bytes(),
        "<call caches>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    let code = vm.load_code(&unit).expect("code");
    let function = function::new(vm, code, globals, builtins).expect("module function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    globals
}

fn attr(vm: &mut VmThread, object: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, object, name).expect("attribute")
}

fn set_attr(vm: &mut VmThread, object: Value, name: &'static str, value: Value) {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::setattr(&mut vm.rt, object, name, value).expect("set attribute");
}

fn opcode_at(vm: &mut VmThread, code: Gc<Code>, op: Op) -> usize {
    vm::code::prepare(vm, code).expect("prepare code before reading instructions");
    code.canon()
        .iter()
        .position(|word| word.op() == Some(op))
        .expect("instruction")
}

#[test]
fn method_pair_handles_instance_shadowing_without_a_bound_method_allocation() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def method(self,x):return x+1\ndef invoke(obj,x):return obj.method(x)\ndef replacement(x):return x+100\n",
            );
            let class = get(&mut vm, globals, "C");
            let object = call::call_value(&mut vm, class, &[], Value::NONE).expect("instance");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            let call_at = opcode_at(&mut vm, caller.code(), Op::CALL_METHOD);
            // Canonical LOAD_METHOD already produces the allocation-free F6 window.
            // LOAD_METHOD_FUNC installation is covered by the attribute slice.
            for value in 0..WARMUP {
                assert_eq!(
                    invoke(&mut vm, caller, &[object, int(value)], &[]).expect("method"),
                    int(value + 1)
                );
            }
            if quicken == Quicken::On {
                assert_eq!(
                    execution_op(caller.code(), call_at),
                    Op::CALL_METHOD_PY_EXACT
                );
                let cached = caller.code().call_sites()[0].cached;
                assert!(
                    cached.is_func(),
                    "the pair caches a function, never a bound method"
                );
            }
            assert_mode(&vm, quicken, step);
            let replacement = get(&mut vm, globals, "replacement");
            set_attr(&mut vm, object, "method", replacement);
            for value in 0..32 {
                assert_eq!(
                    invoke(&mut vm, caller, &[object, int(value)], &[])
                        .expect("instance callable/no-self"),
                    int(value + 100)
                );
            }
            if quicken != Quicken::Off {
                assert!(vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].misses > 0);
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn class_cache_reads_init_live_and_misses_when_metaclass_call_changes() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class Meta(type):pass\nclass C(metaclass=Meta):\n def __init__(self,x):self.x=x\ndef invoke(cls,x):return cls(x)\ndef replacement_init(self,x):self.x=x+10\ndef replacement_call(cls,x):return x+200\n",
            );
            let class = get(&mut vm, globals, "C");
            let meta = get(&mut vm, globals, "Meta");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            let at = opcode_at(&mut vm, caller.code(), Op::CALL);
            for value in 0..WARMUP {
                let object =
                    invoke(&mut vm, caller, &[class, int(value)], &[]).expect("class call");
                assert_eq!(attr(&mut vm, object, "x"), int(value));
            }
            if quicken == Quicken::On {
                assert_eq!(execution_op(caller.code(), at), Op::CALL_NATIVE);
            }
            assert_mode(&vm, quicken, step);
            let replacement = get(&mut vm, globals, "replacement_init");
            set_attr(&mut vm, class, "__init__", replacement);
            let object = invoke(&mut vm, caller, &[class, int(5)], &[]).expect("live init");
            assert_eq!(attr(&mut vm, object, "x"), int(15));
            let replacement = get(&mut vm, globals, "replacement_call");
            set_attr(&mut vm, meta, "__call__", replacement);
            for value in 0..32 {
                assert_eq!(
                    invoke(&mut vm, caller, &[class, int(value)], &[]).expect("new meta call"),
                    int(value + 200)
                );
            }
            if quicken != Quicken::Off {
                assert!(vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].misses > 0);
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

static CONT_INIT_OBSERVATIONS: vm::StateKey =
    vm::StateKey::new("calls-test.cont-init-observations");

fn observe_cont_init(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: this native observer is installed only in a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let base = vm.rt.th.base;
    // SAFETY: a native call publishes the live Python caller and its complete header.
    let ret = abi::FrameRet::from_value(unsafe { vm::frame::header(base, abi::RET_SLOT) });
    assert_eq!(
        ret.kind(),
        abi::FrameKind::Cont,
        "init must not use a nested ENTRY driver"
    );
    let names: Vec<_> = vm
        .python_frames()
        .map(|frame| support::text(frame.function.code().name()))
        .collect();
    assert_eq!(names, ["__init__", "invoke"]);
    assert_eq!(vm.rt.th.depth, 2);

    let pc = vm.rt.th.pc;
    // SAFETY: base/pc describe the published live init frame.
    let frame = unsafe { vm::traceback::live_frame(vm, base, pc) }?;
    let code = attr(vm, frame, "f_code");
    assert_eq!(support::text(attr(vm, code, "co_name")), "__init__");
    let back = attr(vm, frame, "f_back");
    let code = attr(vm, back, "f_code");
    assert_eq!(support::text(attr(vm, code, "co_name")), "invoke");
    assert_eq!(attr(vm, back, "f_back"), Value::NONE);

    // The init body deletes self before calling us. Do not load the kept instance
    // into a Rust local: this collection must find it through the caller's B-3 slot.
    vm.rt.collect();
    let count = vm.state(&CONT_INIT_OBSERVATIONS);
    let count = if count.is_unbound() {
        0
    } else {
        count.as_int()
    };
    vm.set_state(&CONT_INIT_OBSERVATIONS, int(count + 1));
    Ok(Value::NONE)
}

static OBSERVE_CONT_INIT: MethodDef =
    MethodDef::method("observe", NativeFn::NoArgs(observe_cont_init));

fn install_cont_observer(vm: &mut VmThread, globals: Value) {
    let observer =
        descr::new_native_function(&mut vm.rt, &OBSERVE_CONT_INIT, Value::NONE).expect("observer");
    dict_set(vm, globals, "observe", observer);
}

fn traceback_names(vm: &mut VmThread, exception: Value) -> Vec<String> {
    let mut traceback =
        vm::traceback::exception_field(&mut vm.rt, exception, objects::Name::Traceback)
            .expect("traceback");
    let mut names = Vec::new();
    while !traceback.is_none() {
        let frame = attr(vm, traceback, "tb_frame");
        let code = attr(vm, frame, "f_code");
        names.push(support::text(attr(vm, code, "co_name")));
        traceback = attr(vm, traceback, "tb_next");
    }
    names
}

#[test]
fn class_init_continuations_keep_deleted_self_rooted_and_frames_python_visible() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x):\n  self.value=x\n  del self\n  observe()\ndef invoke(cls,x):return cls(x)\n",
            );
            install_cont_observer(&mut vm, globals);
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            for value in 0..64 {
                let object = invoke(&mut vm, caller, &[class, int(value)], &[])
                    .expect("continued constructor");
                assert_eq!(attr(&mut vm, object, "value"), int(value));
                assert_eq!(vm.rt.th.depth, 0);
            }
            assert_eq!(vm.state(&CONT_INIT_OBSERVATIONS), int(64));
            if quicken == Quicken::On {
                let site = caller.code().call_sites()[0];
                assert_eq!(site.cached, class);
                assert!(site.init.is_func());
                assert_eq!(
                    site.class_version,
                    Gc::<objects::Type>::downcast(class)
                        .expect("class")
                        .version
                        .get()
                );
            }
        }
    }
}

#[test]
fn keyword_and_method_class_calls_use_the_same_continuation_binder() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x,*,y):\n  self.value=x+y\n  del self\n  observe()\ndef invoke(cls,x):return cls(x,y=2)\n",
            );
            install_cont_observer(&mut vm, globals);
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            for value in 0..32 {
                let object = invoke(&mut vm, caller, &[class, int(value)], &[])
                    .expect("keyword constructor");
                assert_eq!(attr(&mut vm, object, "value"), int(value + 2));
            }
            assert_eq!(vm.state(&CONT_INIT_OBSERVATIONS), int(32));

            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x):\n  self.value=x\n  del self\n  observe()\nclass Holder:pass\nholder=Holder()\nholder.factory=C\ndef invoke(obj,x):return obj.factory(x)\n",
            );
            install_cont_observer(&mut vm, globals);
            let holder = get(&mut vm, globals, "holder");
            let caller =
                Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("method caller");
            for value in 0..32 {
                let object = invoke(&mut vm, caller, &[holder, int(value)], &[])
                    .expect("method/no-self constructor");
                assert_eq!(attr(&mut vm, object, "value"), int(value));
            }
            assert_eq!(vm.state(&CONT_INIT_OBSERVATIONS), int(64));
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn expanded_class_calls_use_continuations_and_reprobe_after_pack_evaluation() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x,*,y):\n  self.value=x+y\n  del self\n  observe()\ndef invoke(cls,pack):return cls(*pack,y=2)\n",
            );
            install_cont_observer(&mut vm, globals);
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            let pack = tuple::from_slice(&mut vm.rt, &[int(5)]).expect("pack");
            for _ in 0..32 {
                let object =
                    invoke(&mut vm, caller, &[class, pack], &[]).expect("expanded constructor");
                assert_eq!(attr(&mut vm, object, "value"), int(7));
            }
            assert_eq!(vm.state(&CONT_INIT_OBSERVATIONS), int(32));

            let globals = source(
                &mut vm,
                "events=[]\nclass Meta(type):pass\nclass C(metaclass=Meta):\n def __init__(self,x):events.append('init')\ndef replacement(cls,x):return x+100\nclass Pack:\n def __iter__(self):\n  Meta.__call__=replacement\n  events.append('iter')\n  return (5,).__iter__()\ndef invoke(cls,pack):return cls(*pack)\n",
            );
            let class = get(&mut vm, globals, "C");
            let pack_class = get(&mut vm, globals, "Pack");
            let pack =
                call::call_value(&mut vm, pack_class, &[], Value::NONE).expect("pack object");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            assert_eq!(
                invoke(&mut vm, caller, &[class, pack], &[]).expect("reprobed metaclass call"),
                int(105)
            );
            let events = get(&mut vm, globals, "events");
            assert_eq!(repr_of(&mut vm, events), "['iter']");
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn init_exceptions_and_invalid_results_preserve_the_existing_traceback_shape() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class Good:\n def __init__(self,x):pass\nclass Bad:\n def __init__(self,x):return x\nclass Fail:\n def __init__(self,x):raise ValueError('init failed')\nclass Gen:\n def __init__(self,x):yield x\nclass Coro:\n async def __init__(self,x):pass\nclass AsyncGen:\n async def __init__(self,x):yield x\ndef invoke(cls,x):return cls(x)\n",
            );
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            let callable = caller.value(&vm.rt);
            let good = get(&mut vm, globals, "Good");
            for _ in 0..32 {
                invoke(&mut vm, caller, &[good, int(1)], &[]).expect("warm class cache");
            }
            for (name, message, frames) in [
                (
                    "Bad",
                    "TypeError: __init__() should return None, not 'int'",
                    &["invoke"][..],
                ),
                (
                    "Fail",
                    "ValueError: init failed",
                    &["invoke", "__init__"][..],
                ),
                (
                    "Gen",
                    "TypeError: __init__() should return None, not 'generator'",
                    &["invoke"][..],
                ),
                (
                    "Coro",
                    "TypeError: __init__() should return None, not 'coroutine'",
                    &["invoke"][..],
                ),
                (
                    "AsyncGen",
                    "TypeError: __init__() should return None, not 'async_generator'",
                    &["invoke"][..],
                ),
            ] {
                let class = get(&mut vm, globals, name);
                for _ in 0..16 {
                    assert!(
                        call::call_python(&mut vm, callable, &[class, int(1)], Value::NONE)
                            .is_err()
                    );
                    let exception = vm.rt.take_exception();
                    assert_eq!(traceback_names(&mut vm, exception), frames);
                    assert_eq!(support::describe(&mut vm, exception), message);
                    assert_eq!(vm.rt.th.depth, 0);
                }
            }
        }
    }
}

#[test]
fn cached_init_uses_live_function_code_and_defaults_without_changing_the_class_slot() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x):self.value=x\ndef invoke(cls,x):return cls(x)\ndef replacement(self,x,y):self.value=x+y\n",
            );
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            for value in 0..32 {
                let object = invoke(&mut vm, caller, &[class, int(value)], &[]).expect("warm");
                assert_eq!(attr(&mut vm, object, "value"), int(value));
            }
            let init =
                Gc::<Function>::exact(attr(&mut vm, class, "__init__")).expect("init function");
            let replacement =
                Gc::<Function>::exact(get(&mut vm, globals, "replacement")).expect("replacement");
            let version = Gc::<objects::Type>::downcast(class)
                .expect("class")
                .version
                .get();
            function::set_code(&mut vm, init, replacement.code()).expect("replace");
            let defaults = tuple::from_slice(&mut vm.rt, &[int(20)]).expect("default y");
            function::set_field(&mut vm, init, FunctionField::Defaults, defaults).expect("set defaults");
            for value in 0..32 {
                let object =
                    invoke(&mut vm, caller, &[class, int(value)], &[]).expect("live init metadata");
                assert_eq!(attr(&mut vm, object, "value"), int(value + 20));
            }
            assert_eq!(
                Gc::<objects::Type>::downcast(class)
                    .expect("class")
                    .version
                    .get(),
                version
            );
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn a_cached_init_becoming_resumable_is_rechecked_without_executing_its_body() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "events=[]\nclass C:\n def __init__(self,x):self.value=x\ndef generator_init(self,x):\n events.append('ran')\n yield x\ndef invoke(cls,x):return cls(x)\n",
            );
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            for value in 0..32 {
                invoke(&mut vm, caller, &[class, int(value)], &[]).expect("warm");
            }
            let init = Gc::<Function>::exact(attr(&mut vm, class, "__init__")).expect("init");
            let generator = Gc::<Function>::exact(get(&mut vm, globals, "generator_init"))
                .expect("generator code");
            function::set_code(&mut vm, init, generator.code()).expect("replace");
            assert_eq!(
                invoke(&mut vm, caller, &[class, int(1)], &[]).expect_err("generator result"),
                "TypeError: __init__() should return None, not 'generator'"
            );
            let events = get(&mut vm, globals, "events");
            assert_eq!(repr_of(&mut vm, events), "[]");
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn constructor_depth_failure_precedes_init_binding_and_keeps_the_call_destination() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x,*,y):pass\nclass Bad:\n def __init__(self,x):return x\ndef invoke(cls,x):return cls(x)\ndef caught(cls,x):\n result=42\n try:result=cls(x)\n except TypeError:pass\n return result\n",
            );
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            vm.rt.th.recursion_limit = 1;
            assert_eq!(
                invoke(&mut vm, caller, &[class, int(1)], &[]).expect_err("depth before binding"),
                "RecursionError: maximum recursion depth exceeded"
            );
            assert_eq!(vm.rt.th.depth, 0);
            vm.rt.th.recursion_limit = 1000;
            let caught = Gc::<Function>::exact(get(&mut vm, globals, "caught")).expect("caught");
            assert_eq!(
                invoke(&mut vm, caught, &[class, int(1)], &[]).expect("binding error destination"),
                int(42)
            );
            let bad = get(&mut vm, globals, "Bad");
            for _ in 0..32 {
                assert_eq!(
                    invoke(&mut vm, caught, &[bad, int(1)], &[])
                        .expect("post-step error destination"),
                    int(42)
                );
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn allocate_only_and_generic_class_plans_preserve_the_object_protocol() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class Plain:pass\nclass Foreign:\n def __new__(cls,x):return x\n def __init__(self,x):raise ValueError('must not run')\nclass Meta(type):\n def __call__(cls,x):return x+100\nclass Custom(metaclass=Meta):pass\ndef invoke(cls,x):return cls(x)\ndef empty(cls):return cls()\n",
            );
            let plain = get(&mut vm, globals, "Plain");
            let empty =
                Gc::<Function>::exact(get(&mut vm, globals, "empty")).expect("empty caller");
            for _ in 0..32 {
                let object = invoke(&mut vm, empty, &[plain], &[]).expect("allocate-only");
                assert_eq!(vm.rt.type_of(object).value(&vm.rt), plain);
            }
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            assert_eq!(
                invoke(&mut vm, caller, &[plain, int(1)], &[]).expect_err("excess args"),
                "TypeError: Plain() takes no arguments"
            );
            let foreign = get(&mut vm, globals, "Foreign");
            let custom = get(&mut vm, globals, "Custom");
            for value in 0..32 {
                assert_eq!(
                    invoke(&mut vm, caller, &[foreign, int(value)], &[]).expect("foreign new"),
                    int(value)
                );
                assert_eq!(
                    invoke(&mut vm, caller, &[custom, int(value)], &[]).expect("custom meta"),
                    int(value + 100)
                );
            }
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn collect_while_binding(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    rt.collect();
    Ok(Value::NONE)
}

static COLLECT_WHILE_BINDING: MethodDef =
    MethodDef::method("collect", NativeFn::NoArgs(collect_while_binding));

#[test]
fn init_function_stays_rooted_when_default_lookup_replaces_the_class_slot_and_collects() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x,*,y):self.value=x+y\ndef replacement(self,x):self.value=x+100\nclass Key:\n def __hash__(self):return y_hash\n def __eq__(self,other):\n  C.__init__=replacement\n  collect()\n  return other=='y'\ndef invoke(cls,x):return cls(x)\n",
            );
            let collect =
                descr::new_native_function(&mut vm.rt, &COLLECT_WHILE_BINDING, Value::NONE)
                    .expect("collect");
            dict_set(&mut vm, globals, "collect", collect);
            let y = intern::intern_static(&mut vm.rt, "y").expect("keyword name");
            let hash = objects::hashing::hash(&mut vm.rt, y).expect("hash y");
            let hash = objects::int::from_i64(&mut vm.rt, hash).expect("hash int");
            dict_set(&mut vm, globals, "y_hash", hash);
            let key_class = get(&mut vm, globals, "Key");
            let key = call::call_value(&mut vm, key_class, &[], Value::NONE).expect("default key");
            let defaults = dict::new(&mut vm.rt).expect("keyword defaults");
            dict::setitem(
                &mut vm.rt,
                Gc::<Dict>::downcast(defaults).expect("dict"),
                key,
                int(2),
            )
            .expect("default");
            let class = get(&mut vm, globals, "C");
            let init = Gc::<Function>::exact(attr(&mut vm, class, "__init__")).expect("init");
            function::set_field(&mut vm, init, FunctionField::KwDefaults, defaults).expect("set kwdefaults");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            let object =
                invoke(&mut vm, caller, &[class, int(5)], &[]).expect("old init remains alive");
            assert_eq!(attr(&mut vm, object, "value"), int(7));
            let object = invoke(&mut vm, caller, &[class, int(5)], &[]).expect("new init is live");
            assert_eq!(attr(&mut vm, object, "value"), int(105));
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn collect_keyword_names(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    rt.collect();
    let names = Gc::<objects::tuple::Tuple>::downcast(names).expect("live keyword-name tuple");
    assert_eq!(tuple::len(names), 1);
    assert_eq!(support::text(tuple::item(names, 0)), "alpha");
    assert_eq!(args, &[int(42)]);
    Ok(args[0])
}

static COLLECT_KEYWORD_NAMES: MethodDef = MethodDef::method(
    "collect_keywords",
    NativeFn::Keywords(collect_keyword_names),
);

#[test]
fn expanded_keyword_names_are_explicit_roots_across_a_native_collection() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "def invoke(f,pack,kwargs):return f(*pack,**kwargs)\n",
            );
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("caller");
            let native =
                descr::new_native_function(&mut vm.rt, &COLLECT_KEYWORD_NAMES, Value::NONE)
                    .expect("native");
            let keywords = dict::new(&mut vm.rt).expect("keywords");
            dict_set(&mut vm, keywords, "alpha", int(42));
            let pack = vm.rt.shared().consts.empty_tuple;
            for _ in 0..16 {
                assert_eq!(
                    invoke(&mut vm, caller, &[native, pack, keywords], &[]).expect("keyword roots"),
                    int(42)
                );
            }
        }
    }
}

#[test]
fn recursive_constructor_continuations_obey_python_depth_limits() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(
                &mut vm,
                "class C:\n def __init__(self,x):C(x)\ndef invoke(cls,x):return cls(x)\n",
            );
            let class = get(&mut vm, globals, "C");
            let caller = Gc::<Function>::exact(get(&mut vm, globals, "invoke")).expect("function");
            vm.rt.th.recursion_limit = 32;
            assert_eq!(
                invoke(&mut vm, caller, &[class, int(1)], &[]).expect_err("constructor recursion"),
                "RecursionError: maximum recursion depth exceeded"
            );
            assert_eq!(vm.rt.th.depth, 0);
        }
    }
}

#[test]
fn recursive_exact_calls_keep_depth_and_traceback_fault_sites() {
    for (driver, step) in MODES {
        for quicken in QUICKEN_MODES {
            let mut vm = interpreter(driver, step, quicken);
            let globals = source(&mut vm, "def recur(x):return recur(x)\n");
            let function = Gc::<Function>::exact(get(&mut vm, globals, "recur")).expect("function");
            vm.rt.th.recursion_limit = 32;
            assert_eq!(
                invoke(&mut vm, function, &[int(1)], &[]).expect_err("recursion limit"),
                "RecursionError: maximum recursion depth exceeded"
            );
            assert_eq!(vm.rt.th.depth, 0);
            if quicken != Quicken::Off {
                assert!(
                    vm.cache_stats().expect("stats").kinds[SiteKind::Call as usize].specialised > 0
                );
            }
        }
    }
}
