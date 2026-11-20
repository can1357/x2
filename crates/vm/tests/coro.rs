//! Expectations recorded with CPython 3.14.6; all resumable tests stress GC and drivers.

mod support;

use abi::{Ins, Op, Value};
use compiler::{CodeFlags, CodeUnit, ExceptionEntry};
use objects::dict::Dict;
use objects::{
    Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, attribute, call as object_call, descr, dict,
    intern, string, tuple,
};
use support::{
    config, describe_pending, function_unit, int, invoke, make_function, start_vm as start,
};
use vm::generator::{AnyGen, GenState};
use vm::{StateKey, VmThread, call, coro, function};

fn start_installed(config: vm::VmConfig) -> support::TestVm {
    let mut vm = start(config);
    vm::callables::install(&mut vm).expect("callable attributes");
    coro::install(&mut vm).expect("resumable protocols");
    vm::modules::install(&mut vm).expect("module attributes");
    vm::class::install(&mut vm).expect("class protocols");
    vm
}

fn method(vm: &mut VmThread, object: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, name)?;
    let method = attribute::getattr(&mut vm.rt, object, name)?;
    object_call::call(&mut vm.rt, method, args, Value::NONE)
}
fn attr(vm: &mut VmThread, object: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, object, name).expect("attribute")
}
fn failure(vm: &mut VmThread, object: Value, name: &'static str, args: &[Value]) -> String {
    assert!(method(vm, object, name, args).is_err());
    describe_pending(vm)
}
fn resumable(flags: CodeFlags, code: Vec<Ins>) -> CodeUnit {
    let mut unit = function_unit("gen", &[".generator"], code);
    unit.flags |= flags;
    unit.argcount = 0;
    unit
}
fn yielding(flags: CodeFlags) -> CodeUnit {
    resumable(
        flags,
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::RESUME, 1, 0),
            Ins::aj(Op::LOAD_SMALLINT, 2, 11),
            Ins::abc(Op::YIELD, 2, 3, 0),
            Ins::ad(Op::RETURN, 3, 0),
        ],
    )
}
fn create(vm: &mut VmThread, unit: &CodeUnit, args: &[Value]) -> Value {
    let function = make_function(vm, unit);
    invoke(vm, function, args, &[]).expect("create resumable")
}
fn async_yielding() -> CodeUnit {
    let mut unit = yielding(CodeFlags::ASYNC_GENERATOR);
    unit.code[4] = Ins::ad(Op::RETURN_NONE, 0, 0);
    unit
}
fn delegated(flags: CodeFlags) -> CodeUnit {
    let mut unit = function_unit(
        "outer",
        &[".generator", "inner"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::RESUME, 2, 0),
            Ins::ad(Op::MOVE, 3, 1),
            Ins::ad(Op::LOAD_NONE, 4, 0),
            Ins::abc(Op::SEND, 4, 3, 4),
            Ins::x_jump(1),
            Ins::abc(Op::YIELD, 4, 4, 1),
            Ins::ad(Op::RETURN, 4, 0),
        ],
    );
    unit.flags |= flags;
    unit.argcount = 1;
    unit
}

#[test]
fn generator_send_attributes_and_return_values() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        assert_eq!(method(&mut vm, object, "__iter__", &[]), Ok(object));
        assert_eq!(attr(&mut vm, object, "gi_suspended"), Value::FALSE);
        let frame = attr(&mut vm, object, "gi_frame");
        assert!(!frame.is_none());
        assert_eq!(attr(&mut vm, object, "gi_frame"), frame);
        assert_eq!(
            failure(&mut vm, object, "send", &[int(9)]),
            "TypeError: can't send non-None value to a just-started generator"
        );
        assert_eq!(method(&mut vm, object, "__next__", &[]), Ok(int(11)));
        assert_eq!(attr(&mut vm, object, "gi_suspended"), Value::TRUE);
        assert_eq!(attr(&mut vm, object, "gi_running"), Value::FALSE);
        assert_eq!(attr(&mut vm, object, "gi_yieldfrom"), Value::NONE);
        assert_eq!(
            failure(&mut vm, object, "send", &[int(27)]),
            "StopIteration: 27"
        );
        assert_eq!(attr(&mut vm, object, "gi_frame"), Value::NONE);
        assert_eq!(failure(&mut vm, object, "__next__", &[]), "StopIteration: ");
        assert_eq!(method(&mut vm, object, "close", &[]), Ok(Value::NONE));
        let key = vm.rt.name(Name::DunderName);
        let renamed = intern::intern_static(&mut vm.rt, "renamed").expect("name");
        attribute::setattr(&mut vm.rt, object, key, renamed).expect("writable name");
        assert_eq!(attr(&mut vm, object, "__name__"), renamed);
        assert!(attribute::delattr(&mut vm.rt, object, key).is_err());
        assert_eq!(
            describe_pending(&mut vm),
            "TypeError: __name__ must be set to a string object"
        );
    }
}

#[test]
fn close_returns_cleanup_return_value_and_detects_ignored_exit() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let mut unit = yielding(CodeFlags::GENERATOR);
        unit.code
            .extend([Ins::aj(Op::LOAD_SMALLINT, 2, 42), Ins::ad(Op::RETURN, 2, 0)]);
        unit.exceptions.push(ExceptionEntry {
            start: 3,
            end: 4,
            target: 5,
            exc_dst: 4,
        });
        let object = create(&mut vm, &unit, &[]);
        assert_eq!(method(&mut vm, object, "__next__", &[]), Ok(int(11)));
        assert_eq!(method(&mut vm, object, "close", &[]), Ok(int(42)));
        assert_eq!(method(&mut vm, object, "close", &[]), Ok(Value::NONE));
        unit.code[6] = Ins::abc(Op::YIELD, 2, 3, 0);
        unit.code.push(Ins::ad(Op::RETURN_NONE, 0, 0));
        let object = create(&mut vm, &unit, &[]);
        assert_eq!(method(&mut vm, object, "__next__", &[]), Ok(int(11)));
        assert_eq!(
            failure(&mut vm, object, "close", &[]),
            "RuntimeError: generator ignored GeneratorExit"
        );
        assert_eq!(method(&mut vm, object, "close", &[]), Ok(Value::NONE));
    }
}

#[test]
fn throw_normalizes_legacy_forms_and_pep479_chains_the_cause() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        assert_eq!(
            failure(&mut vm, object, "throw", &[]),
            "TypeError: throw expected at least 1 argument, got 0"
        );
        assert_eq!(
            failure(&mut vm, object, "throw", &[int(1)]),
            "TypeError: exceptions must be classes or instances deriving from BaseException, not int"
        );
        let value_error = vm.rt.ty(Exc::ValueError.builtin()).value(&vm.rt);
        assert_eq!(
            failure(&mut vm, object, "throw", &[value_error, int(1), int(2)]),
            "TypeError: throw() third argument must be a traceback object"
        );
        let args = tuple::from_slice(&mut vm.rt, &[int(1), int(2)]).expect("tuple");
        assert_eq!(
            failure(&mut vm, object, "throw", &[value_error, args]),
            "ValueError: (1, 2)"
        );
        let object = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        assert_eq!(method(&mut vm, object, "__next__", &[]), Ok(int(11)));
        let stop = vm.rt.ty(Exc::StopIteration.builtin()).value(&vm.rt);
        assert!(method(&mut vm, object, "throw", &[stop]).is_err());
        let error = vm.rt.take_exception();
        assert_eq!(
            support::describe(&mut vm, error),
            "RuntimeError: generator raised StopIteration"
        );
        let cause = attr(&mut vm, error, "__cause__");
        assert_eq!(vm.rt.type_of(cause), vm.rt.ty(Exc::StopIteration.builtin()));
        assert_eq!(attr(&mut vm, error, "__context__"), cause);
    }
}

#[test]
fn delegation_transfers_sends_returns_throws_and_closes() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let child = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        let outer = create(&mut vm, &delegated(CodeFlags::GENERATOR), &[child]);
        assert_eq!(method(&mut vm, outer, "__next__", &[]), Ok(int(11)));
        assert_eq!(attr(&mut vm, outer, "gi_yieldfrom"), child);
        assert_eq!(
            failure(&mut vm, outer, "send", &[int(73)]),
            "StopIteration: 73"
        );
        let child = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        let outer = create(&mut vm, &delegated(CodeFlags::GENERATOR), &[child]);
        assert_eq!(method(&mut vm, outer, "__next__", &[]), Ok(int(11)));
        assert_eq!(method(&mut vm, outer, "close", &[]), Ok(Value::NONE));
        assert_eq!(gen_state(child), GenState::Finished);
        let child = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        let outer = create(&mut vm, &delegated(CodeFlags::GENERATOR), &[child]);
        assert_eq!(method(&mut vm, outer, "__next__", &[]), Ok(int(11)));
        let cls = vm.rt.ty(Exc::ValueError.builtin()).value(&vm.rt);
        assert_eq!(
            failure(&mut vm, outer, "throw", &[cls, int(9)]),
            "ValueError: 9"
        );
        assert_eq!(gen_state(child), GenState::Finished);
    }
}
fn gen_state(value: Value) -> GenState {
    AnyGen::downcast(value).expect("generator").state()
}

#[test]
fn coroutine_wrappers_and_iterable_coroutines() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let mut unit = yielding(CodeFlags::COROUTINE);
        unit.code[4] = Ins::ad(Op::RETURN_NONE, 0, 0);
        let object = create(&mut vm, &unit, &[]);
        assert_eq!(coro::await_iterator(&mut vm, object), Ok(object));
        let wrapper = method(&mut vm, object, "__await__", &[]).expect("wrapper");
        assert_eq!(method(&mut vm, wrapper, "__iter__", &[]), Ok(wrapper));
        assert_eq!(method(&mut vm, wrapper, "__next__", &[]), Ok(int(11)));
        assert_eq!(
            failure(&mut vm, wrapper, "__next__", &[]),
            "StopIteration: "
        );
        assert_eq!(
            failure(&mut vm, wrapper, "__next__", &[]),
            "RuntimeError: cannot reuse already awaited coroutine"
        );
        assert!(coro::await_iterator(&mut vm, int(3)).is_err());
        assert_eq!(
            describe_pending(&mut vm),
            "TypeError: 'int' object can't be awaited"
        );
        let function = make_function(&mut vm, &yielding(CodeFlags::GENERATOR));
        function.code().set_iterable_coroutine();
        let generator = invoke(&mut vm, function, &[], &[]).expect("generator");
        assert_eq!(coro::await_iterator(&mut vm, generator), Ok(generator));
    }
}

#[test]
fn asyncgen_asend_athrow_aclose_and_default_anext() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = create(&mut vm, &async_yielding(), &[]);
        assert_eq!(coro::aiter(&mut vm, object), Ok(object));
        let step = coro::anext(&mut vm, object, None).expect("anext");
        assert_eq!(method(&mut vm, step, "__await__", &[]), Ok(step));
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "StopIteration: 11"
        );
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "RuntimeError: cannot reuse already awaited __anext__()/asend()"
        );
        let step = coro::anext(&mut vm, object, Some(int(99))).expect("default anext");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "StopIteration: 99"
        );
        let step = coro::anext(&mut vm, object, None).expect("anext");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "StopAsyncIteration: "
        );
        let step = method(&mut vm, object, "athrow", &[int(1)]).expect("athrow defers validation");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "StopIteration: "
        );
        let fresh = create(&mut vm, &async_yielding(), &[]);
        let step = method(&mut vm, fresh, "asend", &[int(7)]).expect("asend");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "TypeError: can't send non-None value to a just-started async generator"
        );
        let step = method(&mut vm, fresh, "aclose", &[]).expect("aclose");
        assert_eq!(
            failure(&mut vm, step, "send", &[int(7)]),
            "RuntimeError: can't send non-None value to a just-started coroutine"
        );
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "StopIteration: "
        );
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "RuntimeError: cannot reuse already awaited aclose()/athrow()"
        );
        let fresh = create(&mut vm, &async_yielding(), &[]);
        let step = method(&mut vm, fresh, "athrow", &[int(1)]).expect("deferred validation");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "TypeError: exceptions must be classes or instances deriving from BaseException, not int"
        );
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "RuntimeError: cannot reuse already awaited aclose()/athrow()"
        );
        assert_eq!(gen_state(fresh), GenState::Created);
    }
}

#[test]
fn delegated_resume_poll_raises_inside_the_generator_before_resuming_its_child() {
    let mut vm = start_installed(config(vm::Driver::Match, false, false));
    let inner = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
    let mut unit = delegated(CodeFlags::GENERATOR);
    unit.code.push(Ins::ad(Op::RETURN, 6, 0));
    unit.exceptions.push(ExceptionEntry {
        start: 4,
        end: 7,
        target: 8,
        exc_dst: 6,
    });
    let outer = create(&mut vm, &unit, &[inner]);
    assert_eq!(method(&mut vm, outer, "__next__", &[]), Ok(int(11)));
    let _ = vm.rt.raise(Exc::ValueError, "interrupted");
    let exception = vm.rt.take_exception();
    vm.request_async_exception(exception);
    assert!(method(&mut vm, outer, "send", &[Value::NONE]).is_err());
    assert!(vm.rt.pending_matches(Exc::StopIteration));
    let stopped = vm.rt.take_exception();
    assert_eq!(attr(&mut vm, stopped, "value"), exception);
    assert_eq!(gen_state(inner), GenState::Suspended);
}

#[test]
fn asyncgen_running_ownership_survives_event_loop_suspension() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let inner = create(&mut vm, &yielding(CodeFlags::GENERATOR), &[]);
        let mut unit = delegated(CodeFlags::ASYNC_GENERATOR);
        unit.code[7] = Ins::abc(Op::YIELD, 4, 4, 0);
        unit.code.push(Ins::ad(Op::RETURN_NONE, 0, 0));
        let object = create(&mut vm, &unit, &[inner]);
        let a = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(method(&mut vm, a, "send", &[Value::NONE]), Ok(int(11)));
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::TRUE);
        assert_eq!(attr(&mut vm, object, "ag_await"), inner);
        let b = method(&mut vm, object, "__anext__", &[]).expect("competing anext");
        assert_eq!(
            failure(&mut vm, b, "send", &[Value::NONE]),
            "RuntimeError: anext(): asynchronous generator is already running"
        );
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::TRUE);
        assert_eq!(failure(&mut vm, a, "send", &[int(38)]), "StopIteration: 38");
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::FALSE);
        let b = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(
            failure(&mut vm, b, "send", &[Value::NONE]),
            "StopAsyncIteration: "
        );
    }
}

#[test]
fn async_for_exposes_the_active_asend_until_its_plain_yield() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let pair = run_source(
            &mut vm,
            "\
class Pause:
    def __await__(self): return (yield 8)
async def source(): yield await Pause()
async def first(stream):
    async for item in stream: return item
stream = source()
result = (stream, first(stream))
",
        );
        let pair = Gc::<tuple::Tuple>::exact(pair).expect("stream and consumer");
        let stream = tuple::item(pair, 0);
        let consumer = tuple::item(pair, 1);
        assert_eq!(
            method(&mut vm, consumer, "send", &[Value::NONE]),
            Ok(int(8))
        );
        let active = attr(&mut vm, consumer, "cr_await");
        assert_eq!(
            vm.rt.type_of(active),
            coro::asend_type(&vm).expect("installed asend")
        );
        assert_eq!(attr(&mut vm, stream, "ag_running"), Value::TRUE);
        let competing = method(&mut vm, stream, "__anext__", &[]).expect("competing step");
        assert_eq!(
            failure(&mut vm, competing, "send", &[Value::NONE]),
            "RuntimeError: anext(): asynchronous generator is already running"
        );
        assert_eq!(attr(&mut vm, consumer, "cr_await"), active);
        assert_eq!(
            failure(&mut vm, consumer, "send", &[int(23)]),
            "StopIteration: 23"
        );
        assert_eq!(attr(&mut vm, stream, "ag_running"), Value::FALSE);
        assert_eq!(
            failure(&mut vm, active, "send", &[Value::NONE]),
            "RuntimeError: cannot reuse already awaited __anext__()/asend()"
        );
    }
}

#[test]
fn asyncgen_close_rejects_an_ordinary_yield_but_not_an_await() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let mut unit = async_yielding();
        unit.code.extend([
            Ins::aj(Op::LOAD_SMALLINT, 2, 42),
            Ins::abc(Op::YIELD, 2, 3, 0),
            Ins::ad(Op::RETURN_NONE, 0, 0),
        ]);
        unit.exceptions.push(ExceptionEntry {
            start: 3,
            end: 4,
            target: 5,
            exc_dst: 4,
        });
        let object = create(&mut vm, &unit, &[]);
        let first = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(
            failure(&mut vm, first, "send", &[Value::NONE]),
            "StopIteration: 11"
        );
        let closing = method(&mut vm, object, "aclose", &[]).expect("aclose");
        assert_eq!(
            failure(&mut vm, closing, "send", &[Value::NONE]),
            "RuntimeError: async generator ignored GeneratorExit"
        );
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::FALSE);
    }
}

// These source-based tests additionally require packages B, C and D (calls/classes,
// access/iteration and exceptions). They exercise arbitrary Python protocol implementations.
static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class));
fn build_class(rt: &mut Rt, _this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    // SAFETY: the fixture always invokes this native callable on a VmThread runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, keywords)
}
fn run_source(vm: &mut VmThread, source: &str) -> Value {
    run_source_with_bindings(vm, source, &[])
}

fn run_source_with_bindings(
    vm: &mut VmThread,
    source: &str,
    bindings: &[(&'static str, Value)],
) -> Value {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "<coro-test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile source: {}", support::describe_pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build class");
    let key = intern::intern_static(&mut vm.rt, "__build_class__").expect("key");
    dict::setitem(&mut vm.rt, namespace, key, build).expect("build class binding");
    let module_key = vm.rt.name(Name::DunderName);
    let module_name = intern::intern_static(&mut vm.rt, "__coro_test__").expect("module");
    dict::setitem(&mut vm.rt, namespace, module_key, module_name).expect("module binding");
    for exc in [
        Exc::ValueError,
        Exc::StopIteration,
        Exc::StopAsyncIteration,
        Exc::GeneratorExit,
        Exc::TypeError,
        Exc::RuntimeError,
    ] {
        let ty = vm.rt.ty(exc.builtin());
        let name = ty.name.get();
        let value = ty.value(&vm.rt);
        dict::setitem(&mut vm.rt, namespace, name, value).expect("exception binding");
    }
    for &(name, value) in bindings {
        let key = intern::intern_static(&mut vm.rt, name).expect("binding name");
        dict::setitem(&mut vm.rt, namespace, key, value).expect("native binding");
    }
    let function = function::new(vm, code, globals, globals).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "result").expect("key");
    dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("result")
}

static ASYNC_WARNING: StateKey = StateKey::new("test.async_method_warning");
static ASYNC_UNRAISABLE: StateKey = StateKey::new("test.async_method_unraisable");

fn record_async_warning(
    vm: &mut VmThread,
    category: Value,
    message: &str,
    stacklevel: usize,
    source: Value,
) -> PyResult<()> {
    let message = string::from_str(&mut vm.rt, message)?;
    let record = tuple::from_slice(
        &mut vm.rt,
        &[category, message, int(stacklevel as i64), source],
    )?;
    vm.set_state(&ASYNC_WARNING, record);
    Ok(())
}

fn reject_async_warning(
    vm: &mut VmThread,
    _category: Value,
    message: &str,
    _stacklevel: usize,
    _source: Value,
) -> PyResult<()> {
    Err(vm.rt.raise(Exc::RuntimeWarning, message.to_owned()))
}

fn new_async_method(vm: &mut VmThread, object: Value, name: &'static str) -> Value {
    match name {
        "__anext__" | "aclose" => method(vm, object, name, &[]),
        "asend" => method(vm, object, name, &[Value::NONE]),
        "athrow" => {
            let class = vm.rt.ty(Exc::ValueError.builtin()).value(&vm.rt);
            method(vm, object, name, &[class])
        }
        _ => unreachable!("the test chooses an async-generator method"),
    }
    .expect("async-generator method")
}

fn finalize_adapter(vm: &mut VmThread, adapter: Value) {
    assert!(
        vm.rt
            .type_of(adapter)
            .has_flags(objects::TypeFlags::HAS_FINALIZER)
    );
    let object = objects::object_of(adapter).expect("adapter header");
    objects::finalize::finalize(&mut vm.rt, object);
    assert!(
        !vm.rt.is_pending(),
        "adapter finalization must not propagate"
    );
}

#[test]
fn unstarted_async_method_finalizers_use_current_qualname_and_warning_source() {
    let mut vm = start_installed(config(vm::Driver::Match, false, true));
    vm.set_sourced_warning_hook(Some(record_async_warning));
    for (name, expected) in [
        ("__anext__", "asend"),
        ("asend", "asend"),
        ("athrow", "athrow"),
        ("aclose", "aclose"),
    ] {
        vm.set_state(&ASYNC_WARNING, Value::UNBOUND);
        let object = create(&mut vm, &async_yielding(), &[]);
        let adapter = new_async_method(&mut vm, object, name);
        assert_eq!(method(&mut vm, adapter, "__await__", &[]), Ok(adapter));
        let key = vm.rt.name(Name::QualName);
        let renamed = intern::intern_static(&mut vm.rt, "updated.qualname").expect("qualname");
        attribute::setattr(&mut vm.rt, object, key, renamed).expect("rename after creation");
        finalize_adapter(&mut vm, adapter);
        let record = Gc::<tuple::Tuple>::exact(vm.state(&ASYNC_WARNING)).expect("warning record");
        let category = vm.rt.ty(Exc::RuntimeWarning.builtin()).value(&vm.rt);
        assert_eq!(tuple::item(record, 0), category);
        assert_eq!(
            support::text(tuple::item(record, 1)),
            format!("coroutine method '{expected}' of 'updated.qualname' was never awaited")
        );
        assert_eq!(tuple::item(record, 2), int(1));
        assert_eq!(tuple::item(record, 3), object);
        assert_eq!(gen_state(object), GenState::Created);
        assert_eq!(method(&mut vm, adapter, "close", &[]), Ok(Value::NONE));
        vm.set_state(&ASYNC_WARNING, Value::UNBOUND);
        finalize_adapter(&mut vm, adapter);
        assert!(vm.state(&ASYNC_WARNING).is_unbound());
    }
    let object = create(&mut vm, &async_yielding(), &[]);
    let adapter = new_async_method(&mut vm, object, "asend");
    let ty = vm.rt.type_of(adapter);
    let partial = objects::instance::new(&mut vm.rt, ty).expect("unfinished constructor");
    finalize_adapter(&mut vm, partial);
    assert!(vm.state(&ASYNC_WARNING).is_unbound());
    method(&mut vm, adapter, "close", &[]).expect("close unused adapter");
}

#[test]
fn failed_first_send_only_suppresses_warnings_when_it_started_the_adapter() {
    let mut vm = start_installed(config(vm::Driver::Match, false, false));
    vm.set_sourced_warning_hook(Some(record_async_warning));
    for name in ["asend", "athrow", "aclose"] {
        vm.set_state(&ASYNC_WARNING, Value::UNBOUND);
        let object = create(&mut vm, &async_yielding(), &[]);
        let adapter = new_async_method(&mut vm, object, name);
        assert!(method(&mut vm, adapter, "send", &[int(1)]).is_err());
        vm.rt.clear_exception();
        finalize_adapter(&mut vm, adapter);
        assert_eq!(vm.state(&ASYNC_WARNING).is_unbound(), name == "asend");
        method(&mut vm, adapter, "close", &[]).expect("close adapter");
    }
}

static CAPTURE_UNRAISABLE: MethodDef =
    MethodDef::method("capture", NativeFn::OneArg(capture_async_unraisable));

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn capture_async_unraisable(rt: &mut Rt, _this: Value, arguments: Value) -> PyResult<Value> {
    // SAFETY: native test callbacks receive a VmThread runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&ASYNC_UNRAISABLE, arguments);
    Ok(Value::NONE)
}

#[test]
fn async_method_warning_errors_report_the_async_generator_not_its_deallocator() {
    let mut vm = start_installed(config(vm::Driver::Match, false, false));
    let name = intern::intern_static(&mut vm.rt, "sys").expect("sys name");
    let sys = vm::module::new(&mut vm.rt, name).expect("sys module");
    let sys_value = sys.value(&vm.rt);
    vm.set_sys_module(sys_value);
    let hook = descr::new_native_function(&mut vm.rt, &CAPTURE_UNRAISABLE, Value::NONE)
        .expect("unraisable hook");
    let key = intern::intern_static(&mut vm.rt, "unraisablehook").expect("hook name");
    dict::setitem(&mut vm.rt, vm::module::namespace(sys), key, hook).expect("install hook");
    vm.set_sourced_warning_hook(Some(reject_async_warning));
    let object = create(&mut vm, &async_yielding(), &[]);
    let adapter = new_async_method(&mut vm, object, "asend");
    finalize_adapter(&mut vm, adapter);
    let report = vm.state(&ASYNC_UNRAISABLE);
    assert!(
        !report.is_unbound(),
        "warning error must reach sys.unraisablehook"
    );
    assert_eq!(attr(&mut vm, report, "object"), Value::NONE);
    let category = vm.rt.ty(Exc::RuntimeWarning.builtin()).value(&vm.rt);
    assert_eq!(attr(&mut vm, report, "exc_type"), category);
    let message = attr(&mut vm, report, "err_msg");
    let shown = support::repr_of(&mut vm, object);
    assert_eq!(
        support::text(message),
        format!("Exception ignored while finalizing async generator {shown}")
    );
    method(&mut vm, adapter, "close", &[]).expect("close adapter");
}

static COLLECT_ADAPTERS: MethodDef =
    MethodDef::method("collect_adapters", NativeFn::NoArgs(collect_async_adapters));

fn collect_async_adapters(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    // SAFETY: this native test function runs inside the fixture's Python driver.
    let vm = unsafe { VmThread::from_rt(rt) };
    let floor = vm.driver_native_sp();
    assert!(
        !floor.is_null(),
        "explicit test collection needs a Python driver"
    );
    // All values needed here are in the published frame or registered roots; no
    // heap values are held solely in native frames below the driver's floor.
    vm.rt.heap_mut().collect_with_native_floor(floor);
    vm.service_collector_queues()?;
    Ok(Value::NONE)
}

#[test]
fn unreachable_async_method_is_automatically_finalized_after_collection() {
    let mut vm = start_installed(config(vm::Driver::Match, false, false));
    vm.set_sourced_warning_hook(Some(record_async_warning));
    let collect = descr::new_native_function(&mut vm.rt, &COLLECT_ADAPTERS, Value::NONE)
        .expect("collector function");
    run_source_with_bindings(
        &mut vm,
        "\
async def stream(): yield 1
def abandon():
    adapter = stream().__anext__()
    del adapter
abandon()
collect_adapters()
result = None
",
        &[("collect_adapters", collect)],
    );
    let record = Gc::<tuple::Tuple>::exact(vm.state(&ASYNC_WARNING)).expect("queued warning");
    assert_eq!(
        support::text(tuple::item(record, 1)),
        "coroutine method 'asend' of 'stream' was never awaited"
    );
    assert_eq!(tuple::item(record, 2), int(1));
    assert!(
        vm.rt
            .is_exact(tuple::item(record, 3), objects::BuiltinType::AsyncGenerator)
    );
}

#[test]
fn await_validation_and_async_for_opcode_diagnostics() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let awaitable = run_source(
            &mut vm,
            "\
class Broken:
    def __await__(self): return 3
async def work(): return await Broken()
result = work()
",
        );
        assert_eq!(
            failure(&mut vm, awaitable, "send", &[Value::NONE]),
            "TypeError: __coro_test__.Broken.__await__() must return an iterator, not int"
        );
        let awaitable = run_source(
            &mut vm,
            "\
async def work():
    async for x in 3: pass
result = work()
",
        );
        assert_eq!(
            failure(&mut vm, awaitable, "send", &[Value::NONE]),
            "TypeError: 'async for' requires an object with __aiter__ method, got int"
        );
        let awaitable = run_source(
            &mut vm,
            "\
class Broken:
    def __aiter__(self): return self
    def __anext__(self): return 3
async def work():
    async for x in Broken(): pass
result = work()
",
        );
        assert_eq!(
            failure(&mut vm, awaitable, "send", &[Value::NONE]),
            "TypeError: 'async for' received an invalid object from __anext__: int"
        );
        let awaitable = run_source(
            &mut vm,
            "\
class ImmediateStop:
    def __aiter__(self): return self
    def __anext__(self): raise StopAsyncIteration()
async def work():
    async for x in ImmediateStop(): return 1
    return 29
result = work()
",
        );
        assert_eq!(
            failure(&mut vm, awaitable, "send", &[Value::NONE]),
            "StopIteration: 29"
        );
    }
}

static FIRST_ITER: MethodDef = MethodDef::method("firstiter", NativeFn::OneArg(firstiter));
fn firstiter(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    let name = intern::intern_static(rt, "hooked")?;
    AnyGen::downcast(value)
        .expect("async generator")
        .set_name(rt, name);
    Ok(Value::NONE)
}

#[test]
fn async_hooks_run_at_awaitable_creation_and_stopiteration_keeps_none_argument() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let hook = descr::new_native_function(&mut vm.rt, &FIRST_ITER, Value::NONE).expect("hook");
        vm.set_asyncgen_hooks(hook, Value::NONE);
        let mut unit = async_yielding();
        unit.code[2] = Ins::ad(Op::LOAD_NONE, 2, 0);
        let object = create(&mut vm, &unit, &[]);
        assert_eq!(support::text(attr(&mut vm, object, "__name__")), "gen");
        let first = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(support::text(attr(&mut vm, object, "__name__")), "hooked");
        assert!(method(&mut vm, first, "send", &[Value::NONE]).is_err());
        assert!(vm.rt.pending_matches(Exc::StopIteration));
        let exception = vm.rt.take_exception();
        let args = attr(&mut vm, exception, "args");
        let args = Gc::<tuple::Tuple>::downcast(args).expect("args");
        assert_eq!(tuple::len(args), 1);
        assert_eq!(tuple::item(args, 0), Value::NONE);
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::FALSE);
        let step = coro::anext(&mut vm, object, Some(Value::NONE)).expect("default anext");
        assert!(method(&mut vm, step, "send", &[Value::NONE]).is_err());
        let exception = vm.rt.take_exception();
        let args = Gc::<tuple::Tuple>::downcast(attr(&mut vm, exception, "args")).expect("args");
        assert_eq!(tuple::len(args), 1);
        assert_eq!(tuple::item(args, 0), Value::NONE);
    }
}

#[test]
fn async_for_firstiter_can_stop_synchronously_without_consuming_the_generator() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let pair = run_source(
            &mut vm,
            "\
def hook(stream): raise StopAsyncIteration()
async def source(): yield 9
async def work():
    stream = source()
    async for item in stream: return 1
    async for item in stream: return item
result = (hook, work())
",
        );
        let pair = Gc::<tuple::Tuple>::exact(pair).expect("hook and consumer");
        vm.set_asyncgen_hooks(tuple::item(pair, 0), Value::NONE);
        assert_eq!(
            failure(&mut vm, tuple::item(pair, 1), "send", &[Value::NONE]),
            "StopIteration: 9"
        );
    }
}

#[test]
fn asyncgen_throw_closes_awaitables_on_validation_errors_and_converts_stopasynciteration() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = create(&mut vm, &async_yielding(), &[]);
        let step = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(
            failure(&mut vm, step, "throw", &[]),
            "TypeError: throw expected at least 1 argument, got 0"
        );
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "RuntimeError: cannot reuse already awaited __anext__()/asend()"
        );
        let step = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "StopIteration: 11"
        );
        let cls = vm.rt.ty(Exc::StopAsyncIteration.builtin()).value(&vm.rt);
        let step = method(&mut vm, object, "athrow", &[cls]).expect("athrow");
        assert_eq!(
            failure(&mut vm, step, "send", &[Value::NONE]),
            "RuntimeError: async generator raised StopAsyncIteration"
        );
    }
}

#[test]
fn arbitrary_delegate_throw_and_close_are_forwarded() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let result = run_source(
            &mut vm,
            "\
class Delegate:
    def __iter__(self): return self
    def __next__(self): return 1
    def throw(self, exc): raise StopIteration(37)
    def close(self): self.closed = True
def outer(d):
    return (yield from d)
d = Delegate()
g = outer(d)
g.send(None)
try: g.throw(ValueError())
except StopIteration as e: result = e.value
",
        );
        assert_eq!(result, int(37));
        let object = run_source(
            &mut vm,
            "\
class Delegate:
    def __iter__(self): return self
    def __next__(self): return 1
    def throw(self, *args): return args
def outer(): yield from Delegate()
g = outer()
g.send(None)
result = g
",
        );
        let forwarded = method(&mut vm, object, "throw", &[int(9), int(10), int(11)])
            .expect("raw throw arguments reach the delegate");
        let forwarded = Gc::<tuple::Tuple>::downcast(forwarded).expect("forwarded args");
        assert_eq!(tuple::len(forwarded), 3);
        assert_eq!(tuple::item(forwarded, 0), int(9));
        assert_eq!(tuple::item(forwarded, 1), int(10));
        assert_eq!(tuple::item(forwarded, 2), int(11));
    }
}

#[test]
fn athrow_after_await_keeps_cpython_continuation_and_arity_error_states() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = run_source(
            &mut vm,
            "\
class Pause:
    def __await__(self): yield 8
async def flow():
    try: yield 1
    except ValueError:
        await Pause()
        yield 2
        yield 3
result = flow()
",
        );
        let first = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(
            failure(&mut vm, first, "send", &[Value::NONE]),
            "StopIteration: 1"
        );
        let cls = vm.rt.ty(Exc::ValueError.builtin()).value(&vm.rt);
        let throwing = method(&mut vm, object, "athrow", &[cls]).expect("athrow");
        assert_eq!(
            method(&mut vm, throwing, "send", &[Value::NONE]),
            Ok(int(8))
        );
        assert_eq!(
            failure(&mut vm, throwing, "send", &[Value::NONE]),
            "StopIteration: 2"
        );
        assert_eq!(
            failure(&mut vm, throwing, "send", &[Value::NONE]),
            "StopIteration: 3"
        );
        assert_eq!(
            failure(&mut vm, throwing, "send", &[Value::NONE]),
            "StopAsyncIteration: "
        );
        assert_eq!(
            failure(&mut vm, throwing, "send", &[Value::NONE]),
            "StopIteration: "
        );
        assert_eq!(
            failure(&mut vm, throwing, "send", &[Value::NONE]),
            "RuntimeError: cannot reuse already awaited aclose()/athrow()"
        );
        // CPython 3.15 checks athrow()'s arity when it is called.
        let object = create(&mut vm, &async_yielding(), &[]);
        assert_eq!(
            failure(&mut vm, object, "athrow", &[]),
            "TypeError: athrow expected at least 1 argument, got 0"
        );
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::FALSE);
    }
}

#[test]
fn generator_reentry_and_coroutine_await_ownership_have_distinct_errors() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = run_source(
            &mut vm,
            "\
def recursive(): yield g.send(None)
g = recursive()
result = g
",
        );
        assert_eq!(
            failure(&mut vm, object, "send", &[Value::NONE]),
            "ValueError: generator already executing"
        );
        let pair = run_source(
            &mut vm,
            "\
class Pause:
    def __await__(self): yield 8
async def child(): await Pause()
async def parent(c): return await c
c = child()
result = (parent(c), parent(c))
",
        );
        let pair = Gc::<tuple::Tuple>::downcast(pair).expect("pair");
        let first = tuple::item(pair, 0);
        let second = tuple::item(pair, 1);
        assert_eq!(method(&mut vm, first, "send", &[Value::NONE]), Ok(int(8)));
        assert_eq!(
            failure(&mut vm, second, "send", &[Value::NONE]),
            "RuntimeError: coroutine is being awaited already"
        );
        assert_eq!(
            failure(&mut vm, first, "send", &[Value::NONE]),
            "StopIteration: "
        );
    }
}

#[test]
fn asyncgen_aclose_can_await_cleanup_and_prevents_concurrent_resumption() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = run_source(
            &mut vm,
            "\
class Pause:
    def __await__(self): yield 8
async def flow():
    try: yield 1
    finally: await Pause()
result = flow()
",
        );
        let first = method(&mut vm, object, "__anext__", &[]).expect("anext");
        assert_eq!(
            failure(&mut vm, first, "send", &[Value::NONE]),
            "StopIteration: 1"
        );
        let closing = method(&mut vm, object, "aclose", &[]).expect("aclose");
        assert_eq!(method(&mut vm, closing, "send", &[Value::NONE]), Ok(int(8)));
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::TRUE);
        let competing = method(&mut vm, object, "aclose", &[]).expect("competing aclose");
        assert_eq!(
            failure(&mut vm, competing, "send", &[Value::NONE]),
            "RuntimeError: aclose(): asynchronous generator is already running"
        );
        assert_eq!(
            failure(&mut vm, closing, "send", &[Value::NONE]),
            "StopIteration: "
        );
        assert_eq!(attr(&mut vm, object, "ag_running"), Value::FALSE);
        assert_eq!(attr(&mut vm, object, "ag_frame"), Value::NONE);
    }
}

#[test]
fn async_with_reports_missing_protocol_and_nonawaitable_enter_result() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let object = run_source(
            &mut vm,
            "\
class Context:
    async def __aexit__(self, *args): pass
async def work():
    async with Context(): pass
result = work()
",
        );
        assert_eq!(
            failure(&mut vm, object, "send", &[Value::NONE]),
            "TypeError: 'Context' object does not support the asynchronous context manager protocol (missed __aenter__ method)"
        );
        let object = run_source(
            &mut vm,
            "\
class Context:
    def __aenter__(self): return 1
    async def __aexit__(self, *args): pass
async def work():
    async with Context(): pass
result = work()
",
        );
        assert_eq!(
            failure(&mut vm, object, "send", &[Value::NONE]),
            "TypeError: 'async with' received an object from __aenter__ that does not implement __await__: int"
        );
    }
}

#[test]
fn async_with_drives_enter_and_exit_and_preserves_the_exception_triple() {
    for (driver, step) in support::MODES {
        let mut vm = start_installed(config(driver, step, true));
        let result = run_source(
            &mut vm,
            "\
class Context:
    async def __aenter__(self): return 17
    async def __aexit__(self, ty, value, tb): return True
async def work():
    async with Context() as x:
        raise ValueError(x)
    return 23
c = work()
try: c.send(None)
except StopIteration as e: result = e.value
",
        );
        assert_eq!(result, int(23));
    }
}

static FINALIZED_AGEN: StateKey = StateKey::new("test.finalized_agen");

#[expect(
    clippy::unnecessary_wraps,
    reason = "a native method's body has the uniform `NativeFn::OneArg` signature"
)]
fn record_finalized_agen(rt: &mut Rt, _this: Value, agen: Value) -> PyResult<Value> {
    // SAFETY: the hook runs on the fixture's interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.set_state(&FINALIZED_AGEN, agen);
    Ok(Value::NONE)
}

static AGEN_FINALIZER: MethodDef =
    MethodDef::method("finalizer", NativeFn::OneArg(record_finalized_agen));

/// CPython 3.14.6: `sys.set_asyncgen_hooks(None, fin)`, then a suspended async generator
/// that becomes unreachable is handed to `fin` (its `finally` does not run).
#[test]
fn collected_suspended_async_generator_goes_to_the_finalizer_hook() {
    let mut vm = start_installed(config(vm::Driver::Match, false, false));
    let hook = descr::new_native_function(&mut vm.rt, &AGEN_FINALIZER, Value::NONE)
        .expect("hook function");
    vm.set_asyncgen_hooks(Value::NONE, hook);
    let collect = descr::new_native_function(&mut vm.rt, &COLLECT_ADAPTERS, Value::NONE)
        .expect("collector function");
    run_source_with_bindings(
        &mut vm,
        "\
async def stream():
    yield 1
    yield 2
def abandon():
    agen = stream()
    try:
        agen.__anext__().send(None)
    except StopIteration:
        pass
abandon()
collect_adapters()
result = None
",
        &[("collect_adapters", collect)],
    );
    let agen = vm.state(&FINALIZED_AGEN);
    assert!(vm.rt.is_exact(agen, objects::BuiltinType::AsyncGenerator));
    assert_eq!(support::text(attr(&mut vm, agen, "__qualname__")), "stream");
}

/// CPython 3.14.6: a suspended async generator still alive at exit is handed to the
/// finalizer hook it saw on its first iteration, even after the hooks were reset.
#[test]
fn suspended_async_generator_alive_at_exit_goes_to_its_finalizer() {
    let mut vm = start_installed(config(vm::Driver::Match, false, false));
    let hook = descr::new_native_function(&mut vm.rt, &AGEN_FINALIZER, Value::NONE)
        .expect("hook function");
    vm.set_asyncgen_hooks(Value::NONE, hook);
    let kept = run_source(
        &mut vm,
        "\
async def kept():
    yield 1
    yield 2
result = kept()
try:
    result.__anext__().send(None)
except StopIteration:
    pass
",
    );
    vm.set_asyncgen_hooks(Value::NONE, Value::NONE);
    assert!(vm.state(&FINALIZED_AGEN).is_unbound());
    vm.finalize_at_exit();
    assert_eq!(vm.state(&FINALIZED_AGEN), kept);
}
