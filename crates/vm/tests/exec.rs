//! Execution contexts (ADR 0179): an execution suspended in the middle of a native call keeps
//! its frames, values and `contextvars` context through collections run by another execution
//! of the same thread, and resumes where it left off.

mod support;

use core::cell::Cell;
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, descr, intern, tuple};
use support::{config, describe_pending, int, start_vm as start};
use vm::exec::{self, ExecContext};
use vm::threads;
use vm::{Driver, VmThread, call, function};

thread_local! {
    /// The test's contexts: the one holding the thread's own execution while the other runs,
    /// and the one the Python code runs on.
    static CONTEXTS: Cell<(*mut ExecContext, *mut ExecContext)> =
        const { Cell::new((null_mut(), null_mut())) };
}

/// The Python code that runs on its own context: it builds values only its frame holds, calls
/// `probe()` (which suspends it, collects and resumes it), then checks them.
const BODY: &str = "
def body():
    chain = None
    i = 0
    while i < 3000:
        chain = (i, [i, i + 1], 'x' + 'y' * (i % 7), chain)
        i += 1
    table = {'key': [7, 8, 9], 'text': 'abc' * 40}
    pair = ([1.5, 2.5], (None, 'tail'))
    probe()
    total = 0
    while chain is not None:
        total += chain[0] + chain[1][1]
        if chain[2] != 'x' + 'y' * (chain[0] % 7):
            return 'bad text'
        chain = chain[3]
    return (total, table['key'], table['text'] == 'abc' * 40, pair[0][1], pair[1][1])

result = body()
";

static PROBE: MethodDef = MethodDef::method("probe", NativeFn::NoArgs(probe));

/// Called from `body()` on the Python context: suspends it into the thread's own execution,
/// collects there with garbage in between, and resumes it.
fn probe(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    // SAFETY: the fixture calls this native function on a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (main, running) = CONTEXTS.get();
    let (main, running) = (NonNull::new(main).unwrap(), NonNull::new(running).unwrap());
    let marker = list::from_slice(&mut vm.rt, &[int(41)])?;
    // SAFETY: `running` is the context this code runs on; `main` holds the thread's own
    // execution. The native stack does not move: this function switches back before it
    // returns.
    unsafe {
        exec::set_context(vm, None, marker)?;
        exec::switch(vm, Some(running), main)?;
    }
    // The thread's own execution: no Python frame (the test called Python from the context
    // only), no `contextvars` context.
    assert!(vm.python_frames().next().is_none());
    // SAFETY: both contexts are live.
    unsafe {
        assert!(exec::context(vm, None)?.is_unbound());
        assert_eq!(exec::context(vm, Some(running))?, marker);
        assert!((*running.as_ptr()).is_suspended());
        let frame = exec::frame(vm, running)?;
        assert!(
            !frame.is_none(),
            "the suspended context shows body()'s frame"
        );
    }
    for round in 0..4 {
        for _ in 0..20_000 {
            let _ = tuple::from_slice(&mut vm.rt, &[int(round), int(2), int(3)])?;
        }
        if round % 2 == 0 {
            vm.rt.collect();
        } else {
            vm.rt.heap_mut().collect_young();
        }
    }
    // SAFETY: as above, back to the Python context.
    unsafe { exec::switch(vm, Some(main), running)? };
    // SAFETY: as above.
    let context = unsafe { exec::context(vm, None)? };
    let context = Gc::<List>::exact(context).expect("the context survived");
    assert_eq!(list::item_at(context, 0), Some(int(41)));
    Ok(Value::NONE)
}

/// Runs [`BODY`] on a fresh context and returns `result`.
fn run_on_context(vm: &mut VmThread) -> Value {
    let main = Box::into_raw(ExecContext::new());
    let running = Box::into_raw(ExecContext::new());
    CONTEXTS.set((main, running));
    let (main, running) = (NonNull::new(main).unwrap(), NonNull::new(running).unwrap());
    let own_stack = vm.rt.th.stack_start;
    // SAFETY: both contexts are fresh; nothing runs between the switches but this thread.
    unsafe { exec::switch(vm, Some(main), running) }.expect("start the context");
    assert_ne!(
        vm.rt.th.stack_start, own_stack,
        "a context runs on its own value stack"
    );
    let unit = vm::source::compile(
        vm,
        BODY.as_bytes(),
        "<exec-test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {}", describe_pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let probe = descr::new_native_function(&mut vm.rt, &PROBE, Value::NONE).expect("probe");
    let key = intern::intern_static(&mut vm.rt, "probe").expect("key");
    dict::setitem(&mut vm.rt, namespace, key, probe).expect("probe binding");
    let function = function::new(vm, code, globals, globals).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "result").expect("key");
    let result = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("result");
    // SAFETY: the context's frames have all returned; ending it frees it.
    unsafe { exec::switch(vm, None, main) }.expect("end the context");
    assert_eq!(
        vm.rt.th.stack_start, own_stack,
        "the thread's own execution resumed"
    );
    // SAFETY: `main` is idle again and no longer used.
    unsafe { exec::free(vm, main) }.expect("free");
    result
}

/// Checks `result == (9000000, [7, 8, 9], True, 2.5, 'tail')` without builtins.
fn check(vm: &mut VmThread, result: Value) {
    let result = Gc::<objects::tuple::Tuple>::exact(result).expect("a tuple");
    let items = tuple::as_slice(&result);
    assert_eq!(items[0], int(9_000_000));
    let key = Gc::<List>::exact(items[1]).expect("a list");
    assert_eq!(list::item_at(key, 2), Some(int(9)));
    assert_eq!(items[2], Value::TRUE);
    assert_eq!(items[3].as_f64(), 2.5);
    let tail = intern::intern_static(&mut vm.rt, "tail").expect("tail");
    assert!(objects::compare::eq(&mut vm.rt, items[4], tail).expect("compare"));
}

#[test]
fn a_suspended_context_survives_collections_and_resumes() {
    for gc_stress in [false, true] {
        let mut vm = start(config(Driver::Match, false, gc_stress));
        let result = run_on_context(&mut vm);
        check(&mut vm, result);
    }
}

#[test]
fn a_suspended_context_survives_on_the_threaded_driver() {
    let mut vm = start(config(Driver::Threaded, false, false));
    let result = run_on_context(&mut vm);
    check(&mut vm, result);
}

#[test]
fn switches_outside_the_rules_change_nothing() {
    let mut vm = start(config(Driver::Match, false, false));
    let idle = NonNull::new(Box::into_raw(ExecContext::new())).unwrap();
    let other = NonNull::new(Box::into_raw(ExecContext::new())).unwrap();
    let own_stack = vm.rt.th.stack_start;
    // SAFETY: both contexts are live; every call below fails before changing anything.
    unsafe {
        assert!(exec::switch(&mut vm, None, idle).is_err(), "nothing to end");
        assert_eq!(
            vm.rt
                .exception_class()
                .map(|class| class.display_name().to_string()),
            Some("SystemError".to_owned())
        );
        vm.rt.clear_exception();
        assert!(
            exec::switch(&mut vm, Some(idle), idle).is_err(),
            "same context"
        );
        vm.rt.clear_exception();
        assert!(
            exec::context(&mut vm, Some(idle)).is_err(),
            "idle holds nothing"
        );
        vm.rt.clear_exception();
        assert_eq!(vm.rt.th.stack_start, own_stack);
        // A context that took over the thread's own execution cannot be freed while running
        // another; freeing an idle one is fine.
        exec::switch(&mut vm, Some(idle), other).expect("start");
        assert!(exec::free(&mut vm, other).is_err(), "the running context");
        vm.rt.clear_exception();
        exec::switch(&mut vm, None, idle).expect("end");
        assert_eq!(vm.rt.th.stack_start, own_stack);
        exec::free(&mut vm, idle).expect("free");
    }
}

/// The class whose instance a thread drops while it has an execution suspended.
const DROPPED: &str = "
log = [None]

class Dropped:
    def __del__(self):
        log[0] = 'finalized'

def make():
    Dropped()
";

static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class));

fn build_class(rt: &mut Rt, _this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    // SAFETY: the fixture calls this native function on a VmThread runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, keywords)
}

/// The contexts the worker thread leaves behind: the one holding its own execution (idle
/// again) and the one it left suspended (orphaned when the thread ended).
static LEFT: [AtomicPtr<ExecContext>; 2] = [AtomicPtr::new(null_mut()), AtomicPtr::new(null_mut())];

/// The parking key the test waits on for the worker.
const DONE_KEY: usize = 0x0179;

/// The worker: suspends an (empty) execution, drops a `Dropped` instance and ends.
fn worker(vm: &mut VmThread, boot: [Value; 4]) {
    let own = Box::into_raw(ExecContext::new());
    let other = Box::into_raw(ExecContext::new());
    let (own_ptr, other_ptr) = (NonNull::new(own).unwrap(), NonNull::new(other).unwrap());
    // SAFETY: fresh contexts; both switches run in this frame, so the native stack never
    // has to move: `other` ends up suspended with no frame.
    unsafe {
        exec::switch(vm, Some(own_ptr), other_ptr).expect("start");
        exec::switch(vm, Some(other_ptr), own_ptr).expect("suspend");
    }
    LEFT[0].store(own, Ordering::SeqCst);
    LEFT[1].store(other, Ordering::SeqCst);
    call::call_value(vm, boot[0], &[], Value::NONE).expect("make()");
    vm.unpark_all(DONE_KEY);
}

#[test]
fn a_thread_ending_with_suspended_executions_finalizes_what_it_dropped() {
    let mut vm = start(config(Driver::Match, false, false));
    // Class bodies need the cell attributes (`__class__`).
    vm::callables::install(&mut vm).expect("callable attributes");
    let unit = vm::source::compile(
        &mut vm,
        DROPPED.as_bytes(),
        "<exec-thread-test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {}", describe_pending(&mut vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let build = descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build");
    let key = intern::intern_static(&mut vm.rt, "__build_class__").expect("key");
    dict::setitem(&mut vm.rt, namespace, key, build).expect("binding");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "dropped").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("binding");
    let function = function::new(&mut vm, code, globals, globals).expect("function");
    call::run_with_locals(&mut vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(&mut vm)));
    let lookup = |vm: &mut VmThread, name: &'static str| {
        let key = intern::intern_static(&mut vm.rt, name).expect("key");
        dict::lookup(&mut vm.rt, namespace, key)
            .expect("lookup")
            .expect(name)
    };
    let make = lookup(&mut vm, "make");
    let log = Gc::<List>::exact(lookup(&mut vm, "log")).expect("log");
    threads::spawn(
        &mut vm,
        worker,
        [make, Value::NONE, Value::NONE, Value::NONE],
        1 << 20,
    )
    .expect("spawn");
    let deadline = Instant::now() + Duration::from_secs(60);
    while vm.has_other_threads() {
        assert!(Instant::now() < deadline, "the worker did not finish");
        let _ = vm.park(
            Some(DONE_KEY),
            Some(Instant::now() + Duration::from_millis(20)),
        );
    }
    // No collection ran on this thread: the worker's end finalized the instance it dropped.
    let finalized = intern::intern_static(&mut vm.rt, "finalized").expect("text");
    let entry = list::item_at(log, 0).expect("an entry");
    assert!(objects::compare::eq(&mut vm.rt, entry, finalized).expect("compare"));
    // SAFETY: the worker's contexts are idle and orphaned; nothing else uses them.
    unsafe {
        for left in &LEFT {
            let context = NonNull::new(left.load(Ordering::SeqCst)).expect("a context");
            exec::free(&mut vm, context).expect("free");
        }
    }
}

/// How many references [`count_release`] released.
static RELEASED: AtomicPtr<()> = AtomicPtr::new(null_mut());

/// Counts a release of a held reference (the test's stand-in for a C call's `Py_DECREF`).
unsafe fn count_release(object: *mut ()) {
    RELEASED.store(object, Ordering::SeqCst);
}

#[test]
fn freeing_a_suspended_context_releases_what_its_calls_held() {
    let mut vm = start(config(Driver::Match, false, false));
    let marker = 0x5eed_usize as *mut ();
    let own = NonNull::new(Box::into_raw(ExecContext::new())).unwrap();
    let other = NonNull::new(Box::into_raw(ExecContext::new())).unwrap();
    // SAFETY: fresh contexts; both switches run in this frame, so the native stack never
    // has to move; `count_release` touches nothing but the test's static.
    unsafe {
        assert!(
            !vm.hold_while_running(marker, count_release),
            "the thread's own execution is never dropped"
        );
        exec::switch(&mut vm, Some(own), other).expect("start");
        assert!(vm.hold_while_running(marker, count_release));
        exec::switch(&mut vm, Some(other), own).expect("suspend");
        assert!(RELEASED.load(Ordering::SeqCst).is_null());
        exec::free(&mut vm, other).expect("free");
        assert_eq!(RELEASED.load(Ordering::SeqCst), marker);
        exec::free(&mut vm, own).expect("free");
    }
}
