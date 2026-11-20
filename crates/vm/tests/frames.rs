//! Frame header round trips, recursion-depth accounting, and generator creation and
//! protocol on code made of the foundation's opcodes.

mod support;

use core::{hint, ptr};

use abi::{
    CALLER_BASE_SLOT, CallerBase, FUNC_SLOT, FrameInfo, FrameKind, FrameRet, INFO_SLOT, Ins, Op,
    RET_SLOT, Value,
};
use compiler::{CodeFlags, NameIdx};
use objects::list;
use objects::{BuiltinType, Exc, PyResult, attribute, intern, string};
use support::{
    config, describe_pending, function_unit, int, invoke, make_function, start_vm as start, text,
};
use vm::frame::{self, header};
use vm::generator::{self, AnyGen, GenState, Sent};
use vm::traceback::{self, FRAME_TYPE, TRACEBACK_TYPE};
use vm::{Driver, StateKey, TypeKey, VmThread};

fn body_returning_none() -> Vec<Ins> {
    vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)]
}

#[test]
fn entry_frame_header_round_trip() {
    let mut vm = start(config(Driver::Match, false, false));
    let function = make_function(
        &mut vm,
        &function_unit("f", &["a", "b"], body_returning_none()),
    );
    let caller = vm.rt.th.base;
    let published_pc = vm.rt.th.pc;
    let base = frame::push_entry(&mut vm, function, &[int(7), int(8)]).expect("push");
    assert_eq!(vm.rt.th.base, base);
    assert_eq!(vm.rt.th.depth, 1);
    // SAFETY: `base` is the frame just pushed.
    unsafe {
        assert_eq!(
            CallerBase::from_value(header(base, CALLER_BASE_SLOT)).base(),
            caller
        );
        let ret = FrameRet::from_value(header(base, RET_SLOT));
        assert_eq!(ret.kind(), FrameKind::Entry);
        assert_eq!(ret.pc(), published_pc);
        assert_eq!(header(base, FUNC_SLOT), function.value(&vm.rt));
        let info = FrameInfo::from_value(header(base, INFO_SLOT));
        assert_eq!((info.ret_dst(), info.flags(), info.nargs()), (0, 0, 2));
        assert_eq!((base.read(), base.add(1).read()), (int(7), int(8)));
        assert_eq!(
            frame::frame_top(base),
            base.add(function.code().framesize())
        );
        assert_eq!(frame::kbase_of(base), function.kbase());
        assert!(vm.rt.th.high_water >= frame::frame_top(base));
        frame::pop_entry(&mut vm, base);
    }
    assert_eq!(vm.rt.th.base, caller);
    assert_eq!(vm.rt.th.depth, 0);
}

#[test]
fn the_recursion_limit_counts_frames() {
    let mut vm = start(config(Driver::Threaded, false, false));
    let function = make_function(&mut vm, &function_unit("f", &[], body_returning_none()));
    vm.rt.th.recursion_limit = 1;
    let base = frame::push_entry(&mut vm, function, &[]).expect("first frame fits the limit");
    assert!(frame::push_entry(&mut vm, function, &[]).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "RecursionError: maximum recursion depth exceeded"
    );
    assert_eq!(vm.rt.th.depth, 1);
    // SAFETY: `base` is the innermost frame.
    unsafe { frame::pop_entry(&mut vm, base) };
    assert_eq!(vm.rt.th.depth, 0);
    assert_eq!(invoke(&mut vm, function, &[], &[]), Ok(Value::NONE));
    vm.rt.th.recursion_limit = 0;
    assert_eq!(
        invoke(&mut vm, function, &[], &[]),
        Err("RecursionError: maximum recursion depth exceeded".to_owned())
    );
}

/// A generator function `def gen(x): return` (resumable: slot 0 is the generator).
fn generator_unit() -> compiler::CodeUnit {
    let mut unit = function_unit("gen", &[".generator", "x"], body_returning_none());
    unit.flags |= CodeFlags::GENERATOR;
    unit.argcount = 1;
    unit.slot_names = vec![NameIdx::new(0), NameIdx::new(1)];
    unit
}

#[test]
fn generators_are_created_by_calls_and_run_by_the_protocol() {
    for (driver, step) in support::MODES {
        let mut vm = start(config(driver, step, false));
        let function = make_function(&mut vm, &generator_unit());
        let object =
            invoke(&mut vm, function, &[int(5)], &[]).expect("a call creates the generator");
        let generator = AnyGen::downcast(object).expect("a generator");
        assert_eq!(generator.state(), GenState::Created);
        // SAFETY: the image holds the code's frame size.
        let (slot0, slot1) = unsafe { (generator.slots().read(), generator.slots().add(1).read()) };
        assert_eq!((slot0, slot1), (object, int(5)));
        assert!(generator::send(&mut vm, generator, int(1)).is_err());
        assert_eq!(
            describe_pending(&mut vm),
            "TypeError: can't send non-None value to a just-started generator"
        );
        assert_eq!(
            generator::send(&mut vm, generator, Value::NONE),
            Ok(Sent::Returned(Value::NONE))
        );
        assert_eq!(generator.state(), GenState::Finished);
        assert_eq!(
            generator::send(&mut vm, generator, Value::NONE),
            Ok(Sent::Returned(Value::NONE))
        );
        assert_eq!(vm.rt.th.depth, 0);
    }
}

#[test]
fn throw_and_close_on_fresh_generators() {
    let mut vm = start(config(Driver::Threaded, false, true));
    let function = make_function(&mut vm, &generator_unit());
    let object = invoke(&mut vm, function, &[int(1)], &[]).expect("generator");
    let generator = AnyGen::downcast(object).expect("a generator");
    let _ = vm.rt.raise(Exc::ValueError, "thrown");
    let exception = vm.rt.take_exception();
    assert!(generator::throw_args(&mut vm, generator, &[exception]).is_err());
    assert_eq!(describe_pending(&mut vm), "ValueError: thrown");
    assert_eq!(generator.state(), GenState::Finished);
    assert_eq!(vm.rt.th.depth, 0);

    let object = invoke(&mut vm, function, &[int(1)], &[]).expect("generator");
    let generator = AnyGen::downcast(object).expect("a generator");
    assert_eq!(generator::close(&mut vm, generator), Ok(Value::NONE));
    assert_eq!(generator.state(), GenState::Finished);
    vm.rt.heap().verify().expect("heap verifies");
}

#[test]
fn generator_frames_are_cached_until_finished() {
    let mut vm = start(config(Driver::Match, false, true));
    let function = make_function(&mut vm, &generator_unit());
    let object = invoke(&mut vm, function, &[int(5)], &[]).expect("generator");
    let generator = AnyGen::downcast(object).expect("a generator");
    let frame = traceback::generator_frame(&mut vm, generator).expect("frame");
    assert!(vm.is_registered_exact(frame, &FRAME_TYPE));
    assert_eq!(traceback::generator_frame(&mut vm, generator), Ok(frame));
    let name = intern::intern_static(&mut vm.rt, "f_locals").expect("intern");
    let locals = attribute::getattr(&mut vm.rt, frame, name).expect("f_locals");
    // PEP 667 (CPython 3.13+): a function frame's `f_locals` is a write-through mapping.
    let x = intern::intern_static(&mut vm.rt, "x").expect("intern");
    assert_eq!(
        objects::container::getitem(&mut vm.rt, locals, x),
        Ok(int(5))
    );
    assert_eq!(
        generator::send(&mut vm, generator, Value::NONE),
        Ok(Sent::Returned(Value::NONE))
    );
    assert_eq!(
        traceback::generator_frame(&mut vm, generator),
        Ok(Value::NONE)
    );
    vm.rt.heap().verify().expect("heap verifies");
}

static REGISTERED: TypeKey = TypeKey::new("registered");
static NEVER_REGISTERED: TypeKey = TypeKey::new("never_registered");

#[test]
fn the_type_registry_is_per_thread_and_open() {
    let mut first = start(config(Driver::Match, false, false));
    let mut second = start(config(Driver::Match, false, false));
    assert!(first.registered_type(&TRACEBACK_TYPE).is_some());
    assert_ne!(
        first.registered_type(&TRACEBACK_TYPE),
        second.registered_type(&TRACEBACK_TYPE)
    );
    assert_eq!(first.registered_type(&NEVER_REGISTERED), None);
    let list_type = first.rt.ty(BuiltinType::List);
    first.register_type(&REGISTERED, list_type);
    assert_eq!(first.registered_type(&REGISTERED), Some(list_type));
    assert_eq!(second.registered_type(&REGISTERED), None);
    let tuple_type = second.rt.ty(BuiltinType::Tuple);
    second.register_type(&REGISTERED, tuple_type);
    assert_eq!(second.registered_type(&REGISTERED), Some(tuple_type));
    let empty = list::from_slice(&mut first.rt, &[]).expect("list");
    assert!(first.is_registered_exact(empty, &REGISTERED));
    first.rt.collect();
    assert_eq!(first.registered_type(&REGISTERED), Some(list_type));
    assert_eq!(REGISTERED.name(), "registered");
}

#[test]
fn python_frames_walk_from_the_published_frame() {
    let mut vm = start(config(Driver::Match, false, false));
    assert_eq!(vm.python_frames().count(), 0);
    let function = make_function(
        &mut vm,
        &function_unit("f", &["a", "b"], body_returning_none()),
    );
    let base = frame::push_entry(&mut vm, function, &[int(1), int(2)]).expect("push");
    vm.rt.th.pc = function.code().at(1);
    let frames: Vec<_> = vm.python_frames().collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(
        (frames[0].base, frames[0].function, frames[0].offset()),
        (base, function, 1)
    );
    // SAFETY: `base` is the innermost frame, pushed above.
    unsafe { frame::pop_entry(&mut vm, base) };
    vm.rt.th.pc = ptr::null();
    assert_eq!(vm.python_frames().count(), 0);
}

static WARNED_CATEGORY: StateKey = StateKey::new("test.warned_category");
static WARNED_TEXT: StateKey = StateKey::new("test.warned_text");

/// A warning hook that records its last call.
fn record_warning(
    vm: &mut VmThread,
    category: Value,
    message: &str,
    stacklevel: usize,
) -> PyResult<()> {
    let text = string::from_str(&mut vm.rt, &format!("{message}|{stacklevel}"))?;
    vm.set_state(&WARNED_TEXT, text);
    vm.set_state(&WARNED_CATEGORY, category);
    Ok(())
}

/// A warning hook that behaves like an `error` filter.
fn reject_warning(
    vm: &mut VmThread,
    _category: Value,
    message: &str,
    _stacklevel: usize,
) -> PyResult<()> {
    Err(vm.rt.raise(Exc::RuntimeWarning, message.to_owned()))
}

#[test]
fn finalizing_a_never_awaited_coroutine_warns() {
    let mut vm = start(config(Driver::Match, false, true));
    let mut unit = function_unit("co", &[".coroutine"], body_returning_none());
    unit.flags |= CodeFlags::COROUTINE;
    unit.argcount = 0;
    let function = make_function(&mut vm, &unit);
    let object = invoke(&mut vm, function, &[], &[]).expect("a call creates the coroutine");
    let coroutine = AnyGen::downcast(object).expect("a coroutine");
    generator::finalize(&mut vm, coroutine);
    assert!(vm.state(&WARNED_TEXT).is_unbound(), "no hook, no warning");
    vm.set_warning_hook(Some(record_warning));
    generator::finalize(&mut vm, coroutine);
    let runtime_warning = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
    assert_eq!(vm.state(&WARNED_CATEGORY), runtime_warning);
    assert_eq!(
        text(vm.state(&WARNED_TEXT)),
        "coroutine 'co' was never awaited|1"
    );
    vm.set_warning_hook(Some(reject_warning));
    generator::finalize(&mut vm, coroutine);
    assert!(
        !vm.rt.is_pending(),
        "an error from the warning is reported as unraisable"
    );
    vm.rt.heap().verify().expect("heap verifies");
}

/// Creates a coroutine of a fresh `co` function and drops every reference to it.
#[inline(never)]
fn abandon_coroutine(vm: &mut VmThread) {
    let mut unit = function_unit("co", &[".coroutine"], body_returning_none());
    unit.flags |= CodeFlags::COROUTINE;
    unit.argcount = 0;
    let function = make_function(vm, &unit);
    let _ = invoke(vm, function, &[], &[]).expect("a call creates the coroutine");
}

/// Overwrites the native stack below the caller, so the abandoned coroutine has no stale
/// copy there for the conservative scan.
#[inline(never)]
#[expect(
    clippy::large_stack_arrays,
    reason = "the buffer must occupy the native stack it overwrites"
)]
const fn scrub_native_stack() {
    let mut buffer = [0_u64; 8192];
    hint::black_box(&mut buffer);
}

#[test]
fn a_dead_never_awaited_coroutine_is_finalized_at_the_next_service() {
    let mut vm = start(config(Driver::Match, false, false));
    vm.set_warning_hook(Some(record_warning));
    abandon_coroutine(&mut vm);
    scrub_native_stack();
    vm.rt.collect();
    assert!(
        vm.state(&WARNED_TEXT).is_unbound(),
        "finalizers never run inside a collection"
    );
    vm.service_collector_queues().expect("service");
    assert_eq!(
        text(vm.state(&WARNED_TEXT)),
        "coroutine 'co' was never awaited|1"
    );
    assert!(!vm.rt.is_pending());
    vm.rt.heap().verify().expect("heap verifies");
}
