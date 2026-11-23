//! Phase 6 item/iterator caches. Expectations recorded with CPython 3.14.6.
//! Only the small smoke test uses the four driver/re-entry modes; semantic tests
//! use Match in all three quickening modes, with one separate focused GC case.
mod support;

use abi::{Ins, Op, Value};
use compiler::IterSite;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::tuple;
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, Type, call, container, descr, int as pyint,
    intern, range, string, typeops,
};
use support::{function_unit, int, invoke, make_function};
use vm::function::Function;
use vm::quicken::{self, SiteKind};
use vm::{Driver, Quicken, VmConfig, VmThread};

const MODES: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];
const EXHAUSTED: Value = match Value::int(-999) {
    Some(value) => value,
    None => unreachable!(),
};

#[derive(Clone, Copy)]
enum Width {
    Narrow,
    Wide,
}

fn start(mode: Quicken, config: VmConfig) -> support::TestVm {
    support::start_vm(VmConfig {
        quicken: mode,
        cache_stats: true,
        ..config
    })
}

fn get_item(vm: &mut VmThread, width: Width) -> (Gc<Function>, u32) {
    let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
    let (core, size) = match width {
        Width::Narrow => {
            words.extend([
                Ins::abc(Op::GET_ITEM, 0, 0, 1),
                Ins::x(0),
                Ins::ad(Op::RETURN, 0, 0),
            ]);
            (1, 10)
        }
        Width::Wide => {
            words.extend(Ins::wide_abc(Op::GET_ITEM, 300, 0, 1));
            words.push(Ins::x(0));
            words.extend(Ins::wide_ad(Op::RETURN, 300, 0));
            (2, 301)
        }
    };
    let mut unit = function_unit("getitem", &["object", "key"], words);
    unit.framesize = size;
    unit.sites.item = 1;
    (make_function(vm, &unit), core)
}

fn next_item(vm: &mut VmThread, width: Width) -> (Gc<Function>, u32) {
    let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
    let (core, size) = match width {
        Width::Narrow => {
            words.extend([
                Ins::aj(Op::LOAD_SMALLINT, 1, -999),
                Ins::abc(Op::ITER_NEXT, 1, 0, 0),
                Ins::x_jump(1),
                Ins::ad(Op::RETURN, 1, 0),
                Ins::ad(Op::RETURN, 1, 0),
            ]);
            (2, 9)
        }
        Width::Wide => {
            words.extend(Ins::wide_aj(Op::LOAD_SMALLINT, 300, -999));
            words.extend(Ins::wide_abc(Op::ITER_NEXT, 300, 0, 0));
            words.push(Ins::x_jump(2));
            words.extend(Ins::wide_ad(Op::RETURN, 300, 0));
            words.extend(Ins::wide_ad(Op::RETURN, 300, 0));
            (4, 301)
        }
    };
    let mut unit = function_unit("nextitem", &["iterator"], words);
    unit.framesize = size;
    unit.sites.iter = vec![IterSite::For];
    (make_function(vm, &unit), core)
}

fn opcode(function: Gc<Function>, pc: u32) -> Op {
    // SAFETY: tests pass verified instruction PCs into their live functions' execution copies.
    unsafe { (*function.code().at(pc)).op().expect("opcode") }
}

fn lookup(vm: &mut VmThread, f: Gc<Function>, object: Value, key: Value) -> Result<Value, String> {
    invoke(vm, f, &[object, key], &[])
}

fn next(vm: &mut VmThread, f: Gc<Function>, iterator: Value) -> Value {
    invoke(vm, f, &[iterator], &[]).unwrap_or_else(|error| panic!("{error}"))
}

fn iterator(vm: &mut VmThread, source: Value) -> Value {
    container::iter(&mut vm.rt, source).expect("iterator")
}

fn stats(vm: &VmThread, kind: SiteKind) -> quicken::KindStats {
    vm.cache_stats().expect("counting driver").kinds[kind as usize]
}

#[test]
fn exact_indexing_negative_bounds_and_dictionary_resizes_in_all_modes() {
    for mode in MODES {
        let mut vm = start(mode, support::config(Driver::Match, false, false));
        let values = [int(10), int(20), int(30)];
        let list = list::from_slice(&mut vm.rt, &values).unwrap();
        let tuple = tuple::from_slice(&mut vm.rt, &values).unwrap();
        for (object, form, name) in [
            (list, Op::GET_ITEM_LIST_INT, "list"),
            (tuple, Op::GET_ITEM_TUPLE_INT, "tuple"),
        ] {
            let (f, pc) = get_item(&mut vm, Width::Narrow);
            for _ in 0..32 {
                for (key, expected) in [(-3, 10), (-1, 30), (0, 10), (2, 30)] {
                    assert_eq!(lookup(&mut vm, f, object, int(key)), Ok(int(expected)));
                }
            }
            if mode == Quicken::On {
                assert_eq!(opcode(f, pc), form);
            }
            if mode == Quicken::Off {
                assert_eq!(opcode(f, pc), Op::GET_ITEM);
            }
            for key in [3, -4, Value::INT_MIN, Value::INT_MAX] {
                assert_eq!(
                    lookup(&mut vm, f, object, int(key)).unwrap_err(),
                    format!("IndexError: {name} index out of range")
                );
            }
            assert_eq!(lookup(&mut vm, f, object, Value::TRUE), Ok(int(20)));
            let enormous =
                pyint::from_str_radix(&mut vm.rt, "1000000000000000000000000000000", 10).unwrap();
            assert!(
                lookup(&mut vm, f, object, enormous)
                    .unwrap_err()
                    .starts_with("IndexError:")
            );
        }
        let value = dict::new(&mut vm.rt).unwrap();
        let dict = Gc::<Dict>::exact(value).unwrap();
        let (f, pc) = get_item(&mut vm, Width::Wide);
        dict::setitem(&mut vm.rt, dict, int(1), int(40)).unwrap();
        for i in 0..96 {
            dict::setitem(&mut vm.rt, dict, int(i + 100), int(i)).unwrap();
            dict::setitem(&mut vm.rt, dict, int(1), int(i + 40)).unwrap();
            assert_eq!(lookup(&mut vm, f, value, int(1)), Ok(int(i + 40)));
        }
        if mode == Quicken::On {
            assert_eq!(opcode(f, pc), Op::GET_ITEM_DICT);
        }
        if mode == Quicken::Off {
            assert_eq!(opcode(f, pc), Op::GET_ITEM);
        }
        dict::delitem(&mut vm.rt, dict, int(1)).unwrap();
        assert_eq!(
            lookup(&mut vm, f, value, int(1)).unwrap_err(),
            "KeyError: 1"
        );
        dict::setitem(&mut vm.rt, dict, int(1), int(123)).unwrap();
        assert_eq!(lookup(&mut vm, f, value, Value::TRUE), Ok(int(123)));
        assert_eq!(
            lookup(&mut vm, f, value, Value::from_f64(1.0)),
            Ok(int(123))
        );
        let key = string::from_str(&mut vm.rt, "string-key").unwrap();
        dict::setitem(&mut vm.rt, dict, key, int(81)).unwrap();
        assert_eq!(lookup(&mut vm, f, value, key), Ok(int(81)));
        let callback_dict = dict::new(&mut vm.rt).unwrap();
        let callback_storage = Gc::<Dict>::exact(callback_dict).unwrap();
        dict::setitem(&mut vm.rt, callback_storage, int(0), int(5)).unwrap();
        let (callback_get, _) = get_item(&mut vm, Width::Narrow);
        for _ in 0..=quicken::COLD {
            assert_eq!(
                lookup(&mut vm, callback_get, callback_dict, int(0)),
                Ok(int(5))
            );
        }
        let custom = instance_with(&mut vm, BuiltinType::Object, CUSTOM_DICT_KEY);
        dict::setitem(&mut vm.rt, callback_storage, custom, int(91)).unwrap();
        // An exact dict can contain user keys: a primitive query colliding with
        // one must bail out before equality and let the canonical protocol run it.
        let before = stats(&vm, SiteKind::Item).misses;
        assert_eq!(
            lookup(&mut vm, callback_get, callback_dict, int(1)),
            Ok(int(91))
        );
        if mode == Quicken::On {
            assert!(stats(&vm, SiteKind::Item).misses > before);
        }
        let counts = stats(&vm, SiteKind::Item);
        if mode == Quicken::Off {
            assert_eq!(counts.specialised, 0);
            assert_eq!(
                vm.cache_stats()
                    .unwrap()
                    .quickened_executions(SiteKind::Item),
                0
            );
        } else {
            assert!(counts.specialised >= 3);
            assert!(
                vm.cache_stats()
                    .unwrap()
                    .quickened_executions(SiteKind::Item)
                    > 0
            );
        }
        if mode == Quicken::On {
            let executions = vm
                .cache_stats()
                .unwrap()
                .quickened_executions(SiteKind::Item);
            assert!((executions - counts.misses) * 100 >= executions * 90);
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn overridden_getitem(_rt: &mut Rt, _this: Value, _key: Value) -> PyResult<Value> {
    Ok(int(91))
}
static OVERRIDE: MethodDef = MethodDef::method("__getitem__", NativeFn::OneArg(overridden_getitem));

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn custom_hash(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(1))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn custom_eq(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(Value::from_bool(other == int(1)))
}
static CUSTOM_DICT_KEY: &[MethodDef] = &[
    MethodDef::method("__hash__", NativeFn::NoArgs(custom_hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(custom_eq)),
];

fn instance_with(vm: &mut VmThread, base: BuiltinType, methods: &'static [MethodDef]) -> Value {
    let name = intern::intern_static(&mut vm.rt, "Sub").unwrap();
    let namespace = dict::new(&mut vm.rt).unwrap();
    let base = vm.rt.ty(base).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base]).unwrap();
    let meta = vm.rt.ty(BuiltinType::Type);
    let class = typeops::new_class(
        &mut vm.rt,
        meta,
        Gc::downcast(name).unwrap(),
        Gc::downcast(bases).unwrap(),
        Gc::downcast(namespace).unwrap(),
        &[],
        Value::NONE,
    )
    .unwrap();
    let ty = Gc::<Type>::downcast(class).unwrap();
    for definition in methods {
        let method = descr::from_method_def(&mut vm.rt, ty, definition).unwrap();
        let name = intern::intern_static(&mut vm.rt, definition.name).unwrap();
        typeops::type_setattr(&mut vm.rt, ty, name, Some(method)).unwrap();
    }
    call::call(&mut vm.rt, class, &[], Value::NONE).unwrap()
}

#[test]
fn subclass_guards_and_permanently_polymorphic_sites_replay_the_canonical_operation() {
    for mode in MODES {
        let mut vm = start(mode, support::config(Driver::Match, false, false));
        for (base, source) in [
            (
                BuiltinType::List,
                list::from_slice(&mut vm.rt, &[int(1)]).unwrap(),
            ),
            (
                BuiltinType::Tuple,
                tuple::from_slice(&mut vm.rt, &[int(1)]).unwrap(),
            ),
            (BuiltinType::Dict, dict::new(&mut vm.rt).unwrap()),
        ] {
            if let Some(dict) = Gc::<Dict>::exact(source) {
                dict::setitem(&mut vm.rt, dict, int(0), int(1)).unwrap();
            }
            let (f, pc) = get_item(&mut vm, Width::Narrow);
            for _ in 0..=quicken::COLD {
                assert_eq!(lookup(&mut vm, f, source, int(0)), Ok(int(1)));
            }
            let object = instance_with(&mut vm, base, core::slice::from_ref(&OVERRIDE));
            let before = stats(&vm, SiteKind::Item).misses;
            for _ in 0..16 {
                assert_eq!(lookup(&mut vm, f, object, int(0)), Ok(int(91)));
            }
            if mode == Quicken::On {
                assert!(stats(&vm, SiteKind::Item).misses > before);
                assert_eq!(opcode(f, pc), Op::GET_ITEM);
            }
        }
        let list = list::from_slice(&mut vm.rt, &[int(1)]).unwrap();
        let tuple = tuple::from_slice(&mut vm.rt, &[int(2)]).unwrap();
        let (f, pc) = get_item(&mut vm, Width::Narrow);
        for _ in 0..12 {
            for object in [list, tuple] {
                for _ in 0..=quicken::MISS_LIMIT {
                    let expected = if object == list { int(1) } else { int(2) };
                    assert_eq!(lookup(&mut vm, f, object, int(0)), Ok(expected));
                }
            }
        }
        let counts = stats(&vm, SiteKind::Item);
        if mode == Quicken::On {
            assert_eq!(opcode(f, pc), Op::GET_ITEM);
            assert!(counts.disabled > 0);
            assert!(counts.despecialised >= u64::from(quicken::MAX_RESPECS));
        } else if mode == Quicken::DeoptStress {
            assert!(counts.misses > 0);
            assert!(counts.despecialised > 0);
            assert_eq!(counts.disabled, 0);
        } else {
            assert_eq!(counts.specialised, 0);
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn custom_next(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(77))
}
static CUSTOM_ITERATOR: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(custom_next)),
];

#[test]
fn exact_iterators_live_mutation_exhaustion_and_big_range_fallback_in_all_modes() {
    for mode in MODES {
        let mut vm = start(mode, support::config(Driver::Match, false, false));
        let list_value = list::from_slice(&mut vm.rt, &[int(10), int(20), int(30)]).unwrap();
        let list = Gc::<List>::exact(list_value).unwrap();
        let (f, pc) = next_item(&mut vm, Width::Narrow);
        let it = iterator(&mut vm, list_value);
        assert_eq!(next(&mut vm, f, it), int(10));
        list::delitem(&mut vm.rt, list, int(0)).unwrap();
        assert_eq!(next(&mut vm, f, it), int(30));
        list::append(&mut vm.rt, list, int(40)).unwrap();
        assert_eq!(next(&mut vm, f, it), int(40));
        assert_eq!(next(&mut vm, f, it), EXHAUSTED);
        list::append(&mut vm.rt, list, int(50)).unwrap();
        assert_eq!(next(&mut vm, f, it), EXHAUSTED);
        if mode == Quicken::On {
            assert_eq!(opcode(f, pc), Op::ITER_NEXT_LIST);
        }
        let tuple = tuple::from_slice(&mut vm.rt, &[int(1), int(2), int(3)]).unwrap();
        let (tuple_next, tuple_pc) = next_item(&mut vm, Width::Wide);
        let range = range::new(&mut vm.rt, int(0), int(4), int(1)).unwrap();
        let (range_next, range_pc) = next_item(&mut vm, Width::Narrow);
        for _ in 0..48 {
            let it = iterator(&mut vm, tuple);
            for value in [1, 2, 3] {
                assert_eq!(next(&mut vm, tuple_next, it), int(value));
            }
            assert_eq!(next(&mut vm, tuple_next, it), EXHAUSTED);
            let it = iterator(&mut vm, range);
            for value in 0..4 {
                assert_eq!(next(&mut vm, range_next, it), int(value));
            }
            assert_eq!(next(&mut vm, range_next, it), EXHAUSTED);
        }
        if mode == Quicken::On {
            assert_eq!(opcode(tuple_next, tuple_pc), Op::ITER_NEXT_TUPLE);
            assert_eq!(opcode(range_next, range_pc), Op::ITER_NEXT_RANGE);
            let executions = vm
                .cache_stats()
                .unwrap()
                .quickened_executions(SiteKind::Iter);
            let misses = stats(&vm, SiteKind::Iter).misses;
            assert!((executions - misses) * 100 >= executions * 90);
        }
        let edge_start = int(Value::INT_MAX - 1);
        let edge_stop = pyint::from_i64(&mut vm.rt, Value::INT_MAX + 3).unwrap();
        let edge = range::new(&mut vm.rt, edge_start, edge_stop, int(1)).unwrap();
        let it = iterator(&mut vm, edge);
        for value in Value::INT_MAX - 1..Value::INT_MAX + 3 {
            let actual = next(&mut vm, range_next, it);
            assert_eq!(pyint::to_i64(actual), Some(value));
        }
        assert_eq!(next(&mut vm, range_next, it), EXHAUSTED);
        let start =
            pyint::from_str_radix(&mut vm.rt, "1000000000000000000000000000000", 10).unwrap();
        let stop =
            pyint::from_str_radix(&mut vm.rt, "1000000000000000000000000000002", 10).unwrap();
        let huge = range::new(&mut vm.rt, start, stop, int(1)).unwrap();
        let (huge_next, huge_pc) = next_item(&mut vm, Width::Narrow);
        let it = iterator(&mut vm, huge);
        assert_eq!(
            pyint::decimal_text(next(&mut vm, huge_next, it)),
            "1000000000000000000000000000000"
        );
        assert_eq!(
            pyint::decimal_text(next(&mut vm, huge_next, it)),
            "1000000000000000000000000000001"
        );
        assert_eq!(next(&mut vm, huge_next, it), EXHAUSTED);
        // A big-int range iterator has no immediate state for ITER_NEXT_RANGE; it advances
        // through its native next body (`container::next`), which handles big ints.
        match mode {
            Quicken::On => assert_eq!(opcode(huge_next, huge_pc), Op::ITER_NEXT_NATIVE),
            Quicken::Off => assert_eq!(opcode(huge_next, huge_pc), Op::ITER_NEXT),
            Quicken::DeoptStress => {}
        }
        let custom = instance_with(&mut vm, BuiltinType::Object, CUSTOM_ITERATOR);
        let custom = iterator(&mut vm, custom);
        for _ in 0..12 {
            for source in [list_value, tuple] {
                let it = iterator(&mut vm, source);
                let expected = if source == list_value {
                    int(20)
                } else {
                    int(1)
                };
                assert_eq!(next(&mut vm, f, it), expected);
                for _ in 0..=quicken::MISS_LIMIT {
                    assert_eq!(next(&mut vm, f, custom), int(77));
                }
            }
        }
        let counts = stats(&vm, SiteKind::Iter);
        if mode == Quicken::Off {
            assert_eq!(counts.specialised, 0);
        } else {
            assert!(counts.specialised >= 3);
            assert!(
                vm.cache_stats()
                    .unwrap()
                    .quickened_executions(SiteKind::Iter)
                    > 0
            );
        }
        if mode == Quicken::On {
            assert!(counts.misses >= u64::from(quicken::MISS_LIMIT));
            assert!(counts.despecialised > 0);
        } else if mode == Quicken::DeoptStress {
            assert!(counts.misses > 0);
            assert!(counts.despecialised > 0);
            assert_eq!(counts.disabled, 0);
        }
    }
}

#[test]
fn get_iter_loop_smoke_in_both_drivers_and_reentry_modes() {
    for (driver, reenter) in support::MODES {
        let mut vm = start(Quicken::On, support::config(driver, reenter, false));
        let source = vm::source::compile(
            &mut vm,
            b"def total(values):\n result = 0\n for value in values:\n  result += value\n return result\n",
            "<cache smoke>",
            &compiler::Options::default(),
        ).unwrap_or_else(|_| panic!("<cache smoke>: {}", support::describe_pending(&mut vm)));
        let f = make_function(&mut vm, &source.children[0]);
        let list = list::from_slice(&mut vm.rt, &[int(1), int(2), int(3)]).unwrap();
        for _ in 0..16 {
            assert_eq!(invoke(&mut vm, f, &[list], &[]), Ok(int(6)));
        }
        assert!(stats(&vm, SiteKind::Iter).specialised > 0);
        // Canonical tables are never rewritten, even when the execution copy is hot.
        assert!(
            f.code()
                .canon()
                .iter()
                .all(|word| word.op() != Some(Op::ITER_NEXT_LIST))
        );
    }
}

#[test]
fn focused_gc_keeps_only_live_values_and_cached_containers() {
    let mut vm = start(Quicken::On, support::config(Driver::Match, false, true));
    let (f, _) = get_item(&mut vm, Width::Wide);
    let value = dict::new(&mut vm.rt).unwrap();
    let dict = Gc::<Dict>::exact(value).unwrap();
    let key = intern::intern_static(&mut vm.rt, "key").unwrap();
    for index in 0..8 {
        let item = string::from_str(&mut vm.rt, &format!("value-{index}")).unwrap();
        dict::setitem(&mut vm.rt, dict, key, item).unwrap();
        vm.rt.collect();
        assert_eq!(lookup(&mut vm, f, value, key), Ok(item));
    }
    assert!(stats(&vm, SiteKind::Item).specialised > 0);
}
