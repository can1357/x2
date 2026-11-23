//! Execution contexts (ADR 0179): an execution suspended in the middle of a native call keeps
//! its frames, values and `contextvars` context through collections run by another execution
//! of the same thread, and resumes where it left off.

mod support;

use core::cell::Cell;
use core::ptr::{NonNull, null_mut};

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, descr, intern, tuple};
use support::{config, describe_pending, int, start_vm as start};
use vm::exec::{self, ExecContext};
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
