//! The script name `x2 FILE.py` runs under, against CPython 3.14.6 (run in
//! `/private/tmp/probe`, reached from a shell in `/tmp/probe`):
//!
//! ```text
//! python3 sub/s.py             __file__ == '/private/tmp/probe/sub/s.py'
//! python3 ./sub/../sub/s.py    __file__ == '/private/tmp/probe/./sub/../sub/s.py'
//! python3 /tmp/probe/sub/s.py  __file__ == '/tmp/probe/sub/s.py'
//! python3 /private/tmp/probe/sub//s.py  __file__ unchanged
//! ```

mod support;

use std::env;
use std::panic;
use std::sync::atomic::{AtomicUsize, Ordering};

use abi::Value;
use objects::string;
use support::{config, int, start, text};
use vm::program::{main_path, run_file};
use vm::{Driver, StateKey, VmThread};

#[test]
fn absolute_paths_stay_as_given() {
    assert_eq!(main_path("/tmp/probe/sub/s.py"), "/tmp/probe/sub/s.py");
    assert_eq!(
        main_path("/private/tmp/probe/sub//s.py"),
        "/private/tmp/probe/sub//s.py"
    );
}

#[test]
fn relative_paths_join_the_current_directory_unnormalised() {
    let cwd = env::current_dir().expect("current directory");
    assert_eq!(
        main_path("./sub/../sub/s.py"),
        format!("{}/./sub/../sub/s.py", cwd.display())
    );
    assert_eq!(main_path("s.py"), format!("{}/s.py", cwd.display()));
}

#[test]
fn an_unreadable_script_exits_with_status_2() {
    let mut vm = start(config(Driver::Match, false, false));
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
}

static ORDER: StateKey = StateKey::new("test.order");
static KEPT: StateKey = StateKey::new("test.kept");

/// Appends `digit` to the decimal number kept under [`ORDER`].
fn record(vm: &mut VmThread, digit: i64) {
    let before = vm.state(&ORDER);
    let value = if before.is_unbound() {
        0
    } else {
        before.as_int()
    };
    vm.set_state(&ORDER, int(value * 10 + digit));
}

fn first(vm: &mut VmThread) {
    record(vm, 1);
}

fn second(vm: &mut VmThread) {
    assert!(!vm.is_finalizing(), "exit hooks run before finalization");
    record(vm, 2);
}

fn reregisters(vm: &mut VmThread) {
    record(vm, 3);
    vm.at_exit(first);
}

#[test]
fn exit_hooks_run_last_first_and_once_on_every_exit_path() {
    let mut vm = start(config(Driver::Match, false, true));
    assert!(vm.state(&ORDER).is_unbound());
    vm.at_exit(first);
    vm.at_exit(second);
    vm.at_exit(reregisters);
    assert!(!vm.is_finalizing());
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
    assert_eq!(vm.state(&ORDER), int(3121));
    assert!(vm.is_finalizing());
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
    assert_eq!(vm.state(&ORDER), int(3121));
}

#[test]
fn native_state_is_per_thread_and_rooted() {
    let mut vm = start(config(Driver::Match, false, true));
    let other = start(config(Driver::Match, false, false));
    let kept = string::from_str(&mut vm.rt, "kept across collections").expect("str");
    vm.set_state(&KEPT, kept);
    vm.rt.collect();
    assert_eq!(text(vm.state(&KEPT)), "kept across collections");
    assert!(other.state(&KEPT).is_unbound());
    vm.set_state(&KEPT, Value::UNBOUND);
    assert!(vm.state(&KEPT).is_unbound());
    assert_eq!(KEPT.name(), "test.kept");
}

static DROP_EXIT_RUNS: AtomicUsize = AtomicUsize::new(0);
static DROP_TEARDOWN_ORDER: AtomicUsize = AtomicUsize::new(0);

fn count_exit(_vm: &mut VmThread) {
    DROP_EXIT_RUNS.fetch_add(1, Ordering::SeqCst);
}

/// Records that it ran after the exit hook (`10 + runs so far`).
fn record_teardown(_vm: &mut VmThread) {
    let exits = DROP_EXIT_RUNS.load(Ordering::SeqCst);
    DROP_TEARDOWN_ORDER.store(10 + exits, Ordering::SeqCst);
}

#[test]
fn dropping_a_thread_runs_its_remaining_hooks() {
    let mut vm = start(config(Driver::Match, false, true));
    vm.at_teardown(record_teardown);
    vm.at_exit(count_exit);
    drop(vm);
    assert_eq!(DROP_EXIT_RUNS.load(Ordering::SeqCst), 1);
    assert_eq!(DROP_TEARDOWN_ORDER.load(Ordering::SeqCst), 11);

    let mut vm = start(config(Driver::Match, false, false));
    vm.at_exit(count_exit);
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
    drop(vm);
    assert_eq!(
        DROP_EXIT_RUNS.load(Ordering::SeqCst),
        2,
        "exit hooks run at most once"
    );
}

static PANIC_EXIT_RUNS: AtomicUsize = AtomicUsize::new(0);
static PANIC_TEARDOWN_RUNS: AtomicUsize = AtomicUsize::new(0);

fn panic_exit(_vm: &mut VmThread) {
    PANIC_EXIT_RUNS.fetch_add(1, Ordering::SeqCst);
}

fn panic_teardown(_vm: &mut VmThread) {
    PANIC_TEARDOWN_RUNS.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn a_panic_runs_only_the_teardown_hooks() {
    let outcome = panic::catch_unwind(|| {
        let mut vm = start(config(Driver::Match, false, false));
        vm.at_exit(panic_exit);
        vm.at_teardown(panic_teardown);
        panic!("unwinding through a live interpreter thread");
    });
    assert!(outcome.is_err());
    assert_eq!(PANIC_EXIT_RUNS.load(Ordering::SeqCst), 0);
    assert_eq!(PANIC_TEARDOWN_RUNS.load(Ordering::SeqCst), 1);
}
