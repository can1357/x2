//! Thread states and the active slot (docs/design/threads.md §3): the fields of a parked
//! thread survive the work of other threads and collections, here on one OS thread.

mod support;

use core::ptr::NonNull;
use std::time::{Duration, Instant};

use abi::{Ins, Op, Value};
use objects::list::{self, List};
use objects::{Exc, Gc, tuple};
use support::{MODES, config, function_unit, int, invoke, make_function, start_vm as start};
use vm::threads::{self, ThreadState};
use vm::{Driver, VmThread};

/// The parking key the main thread of a test waits on for its workers.
const DONE_KEY: usize = 0x5eed;

/// A fresh exception instance of `exc` with `message`.
fn exception(vm: &mut VmThread, exc: Exc, message: &'static str) -> Value {
    let _ = vm.rt.raise(exc, message);
    vm.rt.take_exception()
}

/// The thread state `Interpreter::new` made for its own thread.
fn main_state(vm: &VmThread) -> NonNull<ThreadState> {
    NonNull::new(vm.threads().active()).expect("the main thread state is active")
}

#[test]
fn abi_thread_links_to_its_runtime_and_vm_context() {
    let mut vm = start(config(Driver::Match, false, false));
    let th = vm.thread_ptr();
    let rt = &raw mut vm.rt;
    let context = &raw mut *vm;
    // SAFETY: the VM is live and owns this linked ABI thread and runtime.
    unsafe {
        assert_eq!(VmThread::from_thread_ptr(th), context);
        assert!(core::ptr::eq(objects::Rt::from_thread_ref(th), rt));
        assert!(core::ptr::eq(VmThread::from_rt(&mut *rt), context));
    }
}

#[test]
fn a_parked_thread_keeps_its_fields() {
    let mut vm = start(config(Driver::Match, false, false));
    let main = main_state(&vm);
    let other = vm.new_thread_state(1 << 20).expect("thread state");
    let other = vm.register_thread(other);
    let marker = tuple::from_slice(&mut vm.rt, &[int(1)]).expect("tuple");
    let main_exception = exception(&mut vm, Exc::ValueError, "main");
    vm.set_last_annotated(main_exception);
    assert!(!vm.rt.repr_enter(marker));
    let main_abi = vm.thread_ptr();
    // SAFETY: `other` is registered and its raw ABI pointer remains live.
    let other_abi = unsafe { (*other.as_ptr()).thread() };
    assert_ne!(main_abi.cast_const(), other_abi);
    let other_exception = {
        // SAFETY: both states are registered with `vm`, and this test owns the GIL.
        let vm = unsafe { &mut *VmThread::activate_thread(other) };
        assert_eq!(vm.thread_ptr().cast_const(), other_abi);
        assert!(vm.last_annotated().is_none());
        assert!(vm.handled_exception().is_none());
        assert!(
            !vm.rt.repr_enter(marker),
            "the other thread has no repr in progress"
        );
        let other_exception = exception(vm, Exc::TypeError, "other");
        vm.request_async_exception(other_exception);
        // SAFETY: as above.
        unsafe { VmThread::activate_thread(main) };
        other_exception
    };
    assert_eq!(vm.thread_ptr(), main_abi);
    assert_eq!(vm.last_annotated(), main_exception);
    assert!(vm.rt.repr_enter(marker), "main's repr is still in progress");
    vm.rt.repr_leave(marker);
    assert!(
        vm.service_poll().is_ok(),
        "the asynchronous exception belongs to the other thread"
    );
    for _ in 0..3 {
        vm.rt.collect();
    }
    {
        // SAFETY: this test still owns the GIL and `other` is registered.
        let vm = unsafe { &mut *VmThread::activate_thread(other) };
        assert!(vm.service_poll().is_err());
        let raised = vm.rt.take_exception();
        assert_eq!(raised, other_exception);
        assert_eq!(vm.rt.type_name(raised).to_string(), "TypeError");
        assert!(vm.rt.repr_enter(marker));
        vm.rt.repr_leave(marker);
        // SAFETY: as above.
        unsafe { VmThread::activate_thread(main) };
    }
    assert_eq!(vm.last_annotated(), main_exception);
}

#[test]
fn posted_async_exceptions_reach_parked_and_running_threads() {
    let mut vm = start(config(Driver::Match, false, false));
    let main = main_state(&vm);
    let ident = vm.main_thread_ident();
    let value_error = vm.rt.ty(Exc::ValueError.builtin()).value(&vm.rt);
    assert!(!vm.post_async_exception(0, Some(value_error)));
    assert!(!vm.post_async_exception(ident ^ 1, Some(value_error)));
    // The running thread: the class is instantiated at its next poll.
    assert!(vm.post_async_exception(ident, Some(value_error)));
    assert!(vm.service_poll().is_err());
    assert!(vm.rt.pending_matches(Exc::ValueError));
    vm.rt.clear_exception();
    // A withdrawn post raises nothing.
    assert!(vm.post_async_exception(ident, Some(value_error)));
    assert!(vm.post_async_exception(ident, None));
    assert!(vm.service_poll().is_ok());
    // A parked thread (bound to this OS thread too; the registry finds the newest first).
    let other = vm.new_thread_state(1 << 20).expect("thread state");
    let other = vm.register_thread(other);
    // SAFETY: the state is registered and parked; this test is the interpreter's only thread.
    unsafe { (*other.as_ptr()).bind_current_thread(1 << 20) };
    let instance = exception(&mut vm, Exc::TypeError, "not a class");
    assert!(vm.post_async_exception(ident, Some(instance)));
    assert!(
        vm.service_poll().is_ok(),
        "the post belongs to the parked thread"
    );
    vm.rt.collect();
    {
        // SAFETY: both states are registered and the test owns the GIL.
        let vm = unsafe { &mut *VmThread::activate_thread(other) };
        assert!(vm.service_poll().is_err());
        assert!(vm.rt.pending_matches(Exc::SystemError));
        let raised = vm.rt.take_exception();
        assert_eq!(
            objects::repr::to_str(&mut vm.rt, raised)
                .ok()
                .and_then(Gc::<objects::string::Str>::downcast)
                .expect("a str")
                .to_string(),
            "_PyErr_SetObject: exception TypeError('not a class') is not a BaseException subclass"
        );
        // SAFETY: as above.
        unsafe { VmThread::activate_thread(main) };
    }
    assert!(vm.service_poll().is_ok());
}

/// A worker: calls `boot[0](boot[1])`, allocates (collections run while the other threads
/// are parked), appends the result to the list `boot[2]` and wakes the main thread.
fn worker(vm: &mut VmThread, boot: [Value; 4]) {
    let [function, argument, results, _] = boot;
    let result = vm.rt.call(function, &[argument]).expect("the call returns");
    for value in 0..200 {
        tuple::from_slice(&mut vm.rt, &[int(value), result]).expect("tuple");
    }
    let results = Gc::<List>::downcast(results).expect("results list");
    list::append(&mut vm.rt, results, result).expect("append");
    vm.unpark_all(DONE_KEY);
}

#[test]
fn spawned_threads_run_python_under_the_gil() {
    for (driver, step) in [(Driver::Threaded, false), (Driver::Match, true)] {
        let mut vm = start(config(driver, step, true));
        let identity = make_function(
            &mut vm,
            &function_unit(
                "identity",
                &["x"],
                vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
            ),
        );
        let function = identity.value(&vm.rt);
        let results = list::from_slice(&mut vm.rt, &[]).expect("list");
        for value in 0..3 {
            let argument = tuple::from_slice(&mut vm.rt, &[int(value)]).expect("tuple");
            threads::spawn(
                &mut vm,
                worker,
                [function, argument, results, Value::NONE],
                1 << 20,
            )
            .expect("spawn");
        }
        let results_list = Gc::<List>::downcast(results).expect("results list");
        let deadline = Instant::now() + Duration::from_secs(60);
        while list::len(results_list) < 3 || vm.has_other_threads() {
            assert!(Instant::now() < deadline, "the workers did not finish");
            vm.park(
                Some(DONE_KEY),
                Some(Instant::now() + Duration::from_millis(50)),
            );
        }
        let mut seen: Vec<i64> = (0..3)
            .map(|index| {
                let item = list::item_at(results_list, index).expect("result");
                let item = Gc::<tuple::Tuple>::downcast(item).expect("a worker's tuple");
                tuple::item(item, 0).as_int()
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, [0, 1, 2]);
    }
}

#[test]
fn each_thread_state_runs_frames_on_its_own_value_stack() {
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, true));
        let main = main_state(&vm);
        let mut state = vm.new_thread_state(1 << 20).expect("thread state");
        // As `threads::run` does before a state runs Python: without it the state's native
        // recursion budget is 0 bytes below where it was made.
        state.bind_current_thread(1 << 20);
        let other = vm.register_thread(state);
        let identity = make_function(
            &mut vm,
            &function_unit(
                "identity",
                &["x"],
                vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
            ),
        );
        let main_base = vm.rt.th.base;
        {
            // SAFETY: both states are registered and the test owns the GIL.
            let vm = unsafe { &mut *VmThread::activate_thread(other) };
            let other_base = vm.rt.th.base;
            assert_ne!(main_base, other_base);
            let kept = tuple::from_slice(&mut vm.rt, &[int(2)]).expect("tuple");
            let result =
                invoke(vm, identity, &[kept], &[]).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(result, kept);
            assert_eq!(vm.rt.th.base, other_base);
            // SAFETY: as above.
            unsafe { VmThread::activate_thread(main) };
        }
        assert_eq!(vm.rt.th.base, main_base);
        let result =
            invoke(&mut vm, identity, &[int(5)], &[]).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(result, int(5));
    }
}
