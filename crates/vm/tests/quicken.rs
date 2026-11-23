//! Quickening infrastructure and the pattern slice `LOAD_GLOBAL_CACHED`
//! (docs/contracts/caches.md): specialisation, live-value reloads, misses, the three modes and
//! the statistics.

mod support;

use abi::{Ins, Op, Value};
use compiler::{CodeUnit, NameIdx};
use objects::dict::{self, Dict};
use objects::string;
use objects::{Gc, intern};
use support::{config, describe_pending, function_unit, int, invoke};
use vm::function::{self, Function};
use vm::quicken::{self, SiteKind};
use vm::{Driver, Quicken, VmConfig, VmThread};

/// `def f(): return g` as a hand-built unit: `ENTER; LOAD_GLOBAL r0, g; RETURN r0`.
fn reads_global() -> CodeUnit {
    let mut unit = function_unit(
        "f",
        &[],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::LOAD_GLOBAL, 0, 0),
            Ins::ad(Op::RETURN, 0, 0),
        ],
    );
    unit.names = vec!["g".into()];
    unit.sites.global = vec![NameIdx::new(0)];
    unit
}

/// A thread with quickening `mode` and statistics on.
fn thread(driver: Driver, step: bool, mode: Quicken) -> support::TestVm {
    let mut settings: VmConfig = config(driver, step, false);
    settings.quicken = mode;
    settings.cache_stats = true;
    support::start_vm(settings)
}

/// `f` over fresh `globals` and `builtins` dicts.
fn function_over(vm: &mut VmThread, globals: Value, builtins: Value) -> Gc<Function> {
    let code = vm
        .load_code(&reads_global())
        .unwrap_or_else(|_| panic!("load failed: {}", describe_pending(vm)));
    function::new(vm, code, globals, builtins)
        .unwrap_or_else(|_| panic!("function failed: {}", describe_pending(vm)))
}

/// Sets `namespace[name] = value`.
fn set(vm: &mut VmThread, namespace: Value, name: &'static str, value: Value) {
    let key = intern::intern_static(&mut vm.rt, name).expect("intern");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::exact(namespace).expect("dict"),
        key,
        value,
    )
    .expect("setitem");
}

/// The opcode at word 1 (the `LOAD_GLOBAL`) of `f`'s execution copy.
fn executed_op(function: Gc<Function>) -> Option<Op> {
    // SAFETY: word 1 exists in this three-word code.
    unsafe { *function.code().at(1) }.op()
}

/// Runs `f()` and returns its result.
fn call(vm: &mut VmThread, function: Gc<Function>) -> Value {
    invoke(vm, function, &[], &[]).expect("f() runs")
}

#[test]
fn a_global_load_specialises_and_reloads_the_live_value() {
    for (driver, step) in support::MODES {
        let mut vm = thread(driver, step, Quicken::On);
        let globals = dict::new(&mut vm.rt).expect("dict");
        let builtins = dict::new(&mut vm.rt).expect("dict");
        set(&mut vm, globals, "g", int(5));
        let f = function_over(&mut vm, globals, builtins);
        for _ in 0..quicken::COLD {
            assert_eq!(call(&mut vm, f), int(5));
            assert_eq!(executed_op(f), Some(Op::LOAD_GLOBAL), "cold runs stay canonical");
        }
        assert_eq!(call(&mut vm, f), int(5));
        assert_eq!(
            executed_op(f),
            Some(Op::LOAD_GLOBAL_CACHED),
            "specialised at the first run after the cold ones"
        );
        assert_eq!(
            f.code().canon()[1].op(),
            Some(Op::LOAD_GLOBAL),
            "canonical words untouched"
        );
        assert_eq!(call(&mut vm, f), int(5));
        set(&mut vm, globals, "g", int(6));
        assert_eq!(
            call(&mut vm, f),
            int(6),
            "a value update keeps the guard and reloads"
        );
        set(&mut vm, globals, "other", int(0));
        assert_eq!(
            call(&mut vm, f),
            int(6),
            "a new key misses and runs the canonical load"
        );
        let stats = vm.cache_stats().expect("stats on").kinds[SiteKind::Global as usize];
        assert_eq!(stats.specialised, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.despecialised, 0);
        if !step {
            let executions = vm
                .cache_stats()
                .expect("stats on")
                .quickened_executions(SiteKind::Global);
            assert_eq!(executions, 3, "three runs executed the quickened form");
        }
    }
}

#[test]
fn a_builtin_load_guards_both_dicts() {
    let mut vm = thread(Driver::Threaded, false, Quicken::On);
    let globals = dict::new(&mut vm.rt).expect("dict");
    let builtins = dict::new(&mut vm.rt).expect("dict");
    set(&mut vm, builtins, "g", int(1));
    let f = function_over(&mut vm, globals, builtins);
    for _ in 0..=quicken::COLD {
        assert_eq!(call(&mut vm, f), int(1));
    }
    assert_eq!(executed_op(f), Some(Op::LOAD_GLOBAL_CACHED));
    set(&mut vm, builtins, "g", int(2));
    assert_eq!(call(&mut vm, f), int(2));
    set(&mut vm, globals, "g", int(3));
    assert_eq!(
        call(&mut vm, f),
        int(3),
        "a global shadowing the builtin is seen"
    );
}

#[test]
fn a_site_that_keeps_missing_reverts_and_respecialises() {
    let mut vm = thread(Driver::Match, false, Quicken::On);
    let globals = dict::new(&mut vm.rt).expect("dict");
    let builtins = dict::new(&mut vm.rt).expect("dict");
    set(&mut vm, globals, "g", int(0));
    let f = function_over(&mut vm, globals, builtins);
    for round in 0..40_i64 {
        // A new key every round changes the keys version: every quickened run misses.
        let key = string::from_str(&mut vm.rt, &format!("k{round}")).expect("str");
        dict::setitem(
            &mut vm.rt,
            Gc::<Dict>::exact(globals).expect("dict"),
            key,
            int(round),
        )
        .expect("setitem");
        assert_eq!(call(&mut vm, f), int(0));
    }
    let stats = vm.cache_stats().expect("stats on").kinds[SiteKind::Global as usize];
    assert!(stats.despecialised >= 1, "{stats:?}");
    assert!(stats.disabled <= 1, "{stats:?}");
}

#[test]
fn no_quicken_never_rewrites_and_deopt_stress_stays_correct() {
    let mut off = thread(Driver::Threaded, false, Quicken::Off);
    let globals = dict::new(&mut off.rt).expect("dict");
    set(&mut off, globals, "g", int(7));
    let f = function_over(&mut off, globals, globals);
    for _ in 0..5 {
        assert_eq!(call(&mut off, f), int(7));
    }
    assert_eq!(executed_op(f), Some(Op::LOAD_GLOBAL));
    let stats = off.cache_stats().expect("stats on").kinds[SiteKind::Global as usize];
    assert_eq!(stats.specialised, 0);

    for (driver, step) in support::MODES {
        let mut vm = thread(driver, step, Quicken::DeoptStress);
        let globals = dict::new(&mut vm.rt).expect("dict");
        set(&mut vm, globals, "g", int(0));
        let f = function_over(&mut vm, globals, globals);
        for round in 0..64_i64 {
            set(&mut vm, globals, "g", int(round));
            assert_eq!(call(&mut vm, f), int(round));
        }
    }
}
