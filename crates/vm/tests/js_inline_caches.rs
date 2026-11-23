//! Runtime-only JS cache bytes: shaped stores, mutable keys and arithmetic guard exits.

mod support;

use core::sync::atomic::{AtomicUsize, Ordering};

use abi::{Ins, Op, Value, rooted};
use compiler::{NameIdx, opflags::JS_OP_MUL};
use objects::dict::{self, Dict, DictEvent, FrozenDict};
use objects::{Gc, Rt, intern};
use support::{function_unit, int, invoke, make_function};
use vm::code::listing::CodeListing;
use vm::quicken::SiteKind;
use vm::{Driver, Quicken, VmConfig, VmThread};

static WATCH_MODIFIES: AtomicUsize = AtomicUsize::new(0);

fn watch(_: &mut Rt, event: DictEvent, map: Gc<Dict>, key: Value, new: Value) {
    if event == DictEvent::Modified {
        assert_eq!(dict::get_str(map, Gc::exact(key).unwrap()), Some(int(30)));
        assert_eq!(new, int(31));
        WATCH_MODIFIES.fetch_add(1, Ordering::Relaxed);
    }
}

fn shaped(vm: &mut VmThread, key: Value, second: Value) -> Value {
    let template = dict::literal_template(&mut vm.rt, [key, second].into_iter()).unwrap();
    let layout = Gc::<FrozenDict>::downcast(template).unwrap();
    dict::from_literal_template(&mut vm.rt, layout, &[int(10), int(20)]).unwrap()
}

#[test]
fn js_shaped_overwrites_and_dynamic_keys_do_not_bypass_watchers() {
    let mut vm = support::start_vm(VmConfig {
        cache_stats: true,
        ..support::config(Driver::Threaded, false, false)
    });
    rooted(&mut *vm, 6, |vm, roots| {
        let x = intern::intern_static(&mut vm.rt, "x").unwrap();
        roots.set(0, x);
        let y = intern::intern_static(&mut vm.rt, "y").unwrap();
        roots.set(1, y);
        let first = shaped(vm, x, y);
        roots.set(2, first);
        let second = shaped(vm, x, y);
        roots.set(3, second);
        let a = Gc::<Dict>::exact(first).unwrap();
        let b = Gc::<Dict>::exact(second).unwrap();
        let shape = a.shape.get();
        assert_ne!(shape, 0);
        assert_eq!(shape, b.shape.get());

        let mut member = function_unit("member", &["object", "value"], vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::JS_SET_PROP, 1, 0, 0),
            Ins::abc(Op::JS_GET_PROP, 2, 0, 1),
            Ins::ad(Op::RETURN, 2, 0),
        ]);
        member.names.push("x".into());
        member.sites.attr = vec![NameIdx::new(2), NameIdx::new(2)];
        let member = make_function(vm, &member);
        roots.set(4, member.value(&vm.rt));

        let mut element = function_unit("element", &["object", "key", "value"], vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::JS_SET_ELEM, 2, 0, 1), Ins::x(0),
            Ins::abc(Op::JS_GET_ELEM, 3, 0, 1), Ins::x(1),
            Ins::ad(Op::RETURN, 3, 0),
        ]);
        element.sites.item = 2;
        let element = make_function(vm, &element);
        roots.set(5, element.value(&vm.rt));
        let misses_before = [SiteKind::Attr, SiteKind::Item]
            .map(|kind| vm.cache_stats().unwrap().kinds[kind as usize].misses);
        // A cold site runs canonically twice before it specialises (deferred quickening), so 14
        // calls leave at least ten cached executions.
        for _ in 0..14 {
            assert_eq!(invoke(vm, member, &[first, int(29)], &[]), Ok(int(29)));
            assert_eq!(invoke(vm, element, &[second, x, int(30)], &[]), Ok(int(30)));
        }
        assert_eq!(a.shape.get(), shape, "overwriting retains the ordered layout");
        assert_eq!(b.shape.get(), shape);
        assert_eq!(member.code().execution_op(1), Some(Op::JS_SET_PROP_CACHED));
        assert_eq!(member.code().execution_op(2), Some(Op::JS_GET_PROP_CACHED));
        assert_eq!(element.code().execution_op(1), Some(Op::JS_SET_ELEM_CACHED));
        assert_eq!(element.code().execution_op(3), Some(Op::JS_GET_ELEM_CACHED));
        let stats = vm.cache_stats().unwrap();
        for op in [
            Op::JS_SET_PROP_CACHED,
            Op::JS_GET_PROP_CACHED,
            Op::JS_SET_ELEM_CACHED,
            Op::JS_GET_ELEM_CACHED,
        ] {
            assert!(stats.executions[op as usize] >= 10, "{op:?}");
        }
        for (kind, before) in [SiteKind::Attr, SiteKind::Item].into_iter().zip(misses_before) {
            assert_eq!(stats.kinds[kind as usize].misses, before, "{kind:?}");
        }

        // Same shape, different receiver and key: the entry index alone is not sufficient.
        assert_eq!(invoke(vm, element, &[first, y, int(44)], &[]), Ok(int(44)));
        assert_eq!(dict::get_str(a, Gc::exact(x).unwrap()), Some(int(29)));
        assert_eq!(dict::get_str(b, Gc::exact(y).unwrap()), Some(int(20)));

        vm.rt.set_dict_watch_hook(watch);
        dict::set_watchers(&mut vm.rt, b, 1);
        assert_eq!(b.shape.get(), 0);
        assert_eq!(invoke(vm, element, &[second, x, int(31)], &[]), Ok(int(31)));
        assert_eq!(WATCH_MODIFIES.load(Ordering::Relaxed), 1);
        let stats = vm.cache_stats().unwrap();
        assert!(stats.kinds[SiteKind::Item as usize].misses >= misses_before[1] + 2);
    });
}

#[test]
fn js_numeric_quickening_wide_preserves_negative_zero_and_nan() {
    for quicken in [Quicken::On, Quicken::Off, Quicken::DeoptStress] {
        let mut vm = support::start_vm(VmConfig {
            quicken,
            cache_stats: true,
            ..support::config(Driver::Match, false, false)
        });
        let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
        words.extend(Ins::wide_abc(Op::JS_BINOP, 300, 0, 1));
        words.push(Ins::x(JS_OP_MUL));
        words.extend(Ins::wide_ad(Op::RETURN, 300, 0));
        let mut unit = function_unit("mul", &["a", "b"], words);
        unit.framesize = 301;
        let function = make_function(&mut vm, &unit);
        for _ in 0..16 {
            assert_eq!(invoke(&mut vm, function, &[int(7), int(8)], &[]), Ok(int(56)));
        }
        let mut listing = String::new();
        compiler::write_listing(&mut listing, &CodeListing::new(function.code(), true)).unwrap();
        let core = function.code().execution_op(2);
        if quicken == Quicken::On {
            assert_eq!(core, Some(Op::JS_BINOP_NUMERIC));
            assert!(listing.contains("JS_BINOP_NUMERIC specialised"), "{listing}");
            assert!(vm.cache_stats().unwrap().executions[Op::JS_BINOP_NUMERIC as usize] > 8);
        } else if quicken == Quicken::Off {
            assert_eq!(core, Some(Op::JS_BINOP));
            assert!(listing.contains("JS_BINOP disabled"), "{listing}");
        }
        assert_eq!(invoke(&mut vm, function, &[int(-2), int(0)], &[]), Ok(Value::from_f64(-0.0)));
        let nan = invoke(&mut vm, function, &[Value::from_f64(f64::NAN), int(1)], &[]).unwrap();
        assert!(nan.is_float() && nan.as_f64().is_nan());
        for _ in 0..16 {
            assert_eq!(invoke(&mut vm, function, &[Value::from_f64(1.5), int(2)], &[]), Ok(Value::from_f64(3.0)));
        }
        if quicken == Quicken::On {
            assert_eq!(function.code().canon()[2].op(), Some(Op::JS_BINOP));
            assert!(vm.cache_stats().unwrap().kinds[SiteKind::JsBinop as usize].despecialised > 0);
        }
    }
}

#[test]
fn js_integer_arithmetic_specializes_without_truncating_or_coercing_misses() {
    use compiler::opflags::{JS_OP_ADD, JS_OP_SUB};

    for (op, byte, unit) in [(JS_OP_ADD, Op::JS_BINOP_INT_ADD, 1), (JS_OP_SUB, Op::JS_BINOP_INT_SUB, -1)] {
        let mut vm = support::start_vm(VmConfig {
            quicken: Quicken::On,
            ..support::config(Driver::Threaded, false, false)
        });
        let code = function_unit("arithmetic", &["a", "b"], vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::JS_BINOP, 0, 0, 1), Ins::x(op), Ins::ad(Op::RETURN, 0, 0),
        ]);
        let function = make_function(&mut vm, &code);
        for _ in 0..16 {
            assert_eq!(invoke(&mut vm, function, &[int(4), int(unit)], &[]), Ok(int(5)));
        }
        assert_eq!(function.code().execution_op(1), Some(byte));
        assert_eq!(invoke(&mut vm, function, &[int(Value::INT_MAX), int(unit)], &[]),
            Ok(Value::from_f64((Value::INT_MAX + 1) as f64)));
        assert_eq!(invoke(&mut vm, function, &[Value::from_f64(0.25), int(unit)], &[]),
            Ok(Value::from_f64(1.25)));
    }
}
