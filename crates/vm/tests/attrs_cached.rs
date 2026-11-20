//! Phase 6 attribute/method cache semantics, with expectations recorded on CPython 3.14.6.
mod support;

use abi::{Ins, Op, Value};
use compiler::{CallSite, ExceptionEntry, NameIdx};
use objects::dict::{self, Dict};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, descr, intern, tuple,
    typeops,
};
use support::{
    MODES, config, describe_pending, function_unit, int, invoke, make_function, start_vm as start,
};
use vm::function::Function;
use vm::quicken::SiteKind;
use vm::{Quicken, VmThread, callables, module, modules};

const MODES_QUICKEN: [Quicken; 3] = [Quicken::On, Quicken::Off, Quicken::DeoptStress];
const WARM: i64 = 256;
const SLOT_NAMES: &[&str] = &["x"];
#[derive(Clone, Copy)]
enum Width {
    Narrow,
    Wide,
}

fn interpreter(mut settings: vm::VmConfig, mode: Quicken) -> support::TestVm {
    settings.quicken = mode;
    settings.cache_stats = true;
    let mut vm = start(settings);
    callables::install(&mut vm).expect("callable attributes");
    modules::install(&mut vm).expect("module attributes");
    vm
}
fn get(vm: &mut VmThread, object: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, object, name)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)))
}
fn put(vm: &mut VmThread, object: Value, name: &'static str, value: Value) {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::setattr(&mut vm.rt, object, name, value)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
}
fn delete(vm: &mut VmThread, object: Value, name: &'static str) {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::delattr(&mut vm.rt, object, name)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
}
fn class(vm: &mut VmThread, name: &'static str, slots: Option<&[&'static str]>) -> Value {
    let object = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
    derive(vm, name, object, slots)
}
fn derive(
    vm: &mut VmThread,
    name: &'static str,
    base: Value,
    slots: Option<&[&'static str]>,
) -> Value {
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    if let Some(slots) = slots {
        let values = if slots.is_empty() {
            vm.rt.shared().consts.empty_tuple
        } else {
            support::kw(vm, slots)
        };
        let key = vm.rt.name(objects::Name::Slots);
        dict::setitem(
            &mut vm.rt,
            Gc::<Dict>::downcast(namespace).expect("dict"),
            key,
            values,
        )
        .expect("slots");
    }
    let name = intern::intern_static(&mut vm.rt, name).expect("class name");
    let bases = tuple::from_slice(&mut vm.rt, &[base]).expect("bases");
    let metaclass = vm.rt.ty(BuiltinType::Type);
    typeops::call_type(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )
    .unwrap_or_else(|_| panic!("create class: {}", describe_pending(vm)))
}
fn instance(vm: &mut VmThread, class: Value) -> Value {
    typeops::call_type(
        &mut vm.rt,
        Gc::<Type>::downcast(class).expect("class"),
        &[],
        Value::NONE,
    )
    .unwrap_or_else(|_| panic!("new instance: {}", describe_pending(vm)))
}
fn native_method(vm: &mut VmThread, class: Value, definition: &'static MethodDef) -> Value {
    descr::from_method_def(
        &mut vm.rt,
        Gc::<Type>::downcast(class).expect("class"),
        definition,
    )
    .expect("native method")
}

fn reader(vm: &mut VmThread, name: &'static str, width: Width) -> (Gc<Function>, usize, usize) {
    let wide = matches!(width, Width::Wide);
    let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
    let site = if wide { 300 } else { 0 };
    let at;
    if wide {
        words.extend(Ins::wide_ad(Op::MOVE, 300, 0));
        at = words.len();
        words.extend(Ins::wide_abc(Op::LOAD_ATTR, 300, 300, site as u16));
        words.extend(Ins::wide_ad(Op::RETURN, 300, 0));
    } else {
        at = words.len();
        words.push(Ins::abc(Op::LOAD_ATTR, 0, 0, 0));
        words.push(Ins::ad(Op::RETURN, 0, 0));
    }
    let mut unit = function_unit("read_attr", &["object"], words);
    unit.names.push(name.into());
    unit.sites.attr = vec![NameIdx::new(1); site + 1];
    if wide {
        unit.framesize = 304;
    }
    (make_function(vm, &unit), at, site)
}
fn writer(vm: &mut VmThread, name: &'static str, width: Width) -> (Gc<Function>, usize, usize) {
    let wide = matches!(width, Width::Wide);
    let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
    let site = if wide { 300 } else { 0 };
    let at;
    if wide {
        words.extend(Ins::wide_ad(Op::MOVE, 300, 0));
        words.extend(Ins::wide_ad(Op::MOVE, 301, 1));
        at = words.len();
        words.extend(Ins::wide_abc(Op::STORE_ATTR, 301, 300, site as u16));
        words.extend(Ins::wide_ad(Op::RETURN, 301, 0));
    } else {
        at = words.len();
        words.push(Ins::abc(Op::STORE_ATTR, 1, 0, 0));
        words.push(Ins::ad(Op::RETURN, 1, 0));
    }
    let mut unit = function_unit("write_attr", &["object", "value"], words);
    unit.names.push(name.into());
    unit.sites.attr = vec![NameIdx::new(2); site + 1];
    if wide {
        unit.framesize = 304;
    }
    (make_function(vm, &unit), at, site)
}
fn execution(function: Gc<Function>, at: usize) -> Op {
    // SAFETY: tests pass verified instruction starts in this live code object.
    let first = unsafe { *function.code().at(at as u32) };
    if first.op() == Some(Op::WIDE) {
        // SAFETY: every prefix has its verified core word.
        unsafe {
            (*function.code().at(at as u32 + 1))
                .op()
                .expect("core opcode")
        }
    } else {
        first.op().expect("opcode")
    }
}
fn read(vm: &mut VmThread, function: Gc<Function>, object: Value) -> Value {
    invoke(vm, function, &[object], &[]).unwrap_or_else(|error| panic!("read: {error}"))
}
fn warm_read(vm: &mut VmThread, function: Gc<Function>, object: Value, expected: Value) {
    for _ in 0..WARM {
        assert_eq!(read(vm, function, object), expected);
    }
}
fn assert_mode(vm: &VmThread, mode: Quicken) {
    let step = vm.config().step_reenter;
    let stats = vm.cache_stats().expect("stats");
    let attr = stats.kinds[SiteKind::Attr as usize];
    match mode {
        Quicken::Off => {
            assert_eq!(attr.specialised, 0);
            assert_eq!(attr.misses, 0);
        }
        Quicken::On => {
            assert!(attr.specialised > 0);
            if !step {
                let total = stats.quickened_executions(SiteKind::Attr);
                assert!(total > 0);
                assert!((total - attr.misses) * 10 >= total * 9, "{attr:?}");
            }
        }
        Quicken::DeoptStress => {
            assert!(attr.specialised > 0);
            assert_eq!(attr.disabled, 0);
        }
    }
    if step {
        assert_eq!(stats.quickened_executions(SiteKind::Attr), 0);
    }
}

#[test]
fn inline_and_slot_loads_and_stores_quicken_with_narrow_and_wide_operands() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            for (slots, load_op, store_op) in [
                (None, Op::LOAD_ATTR_DICT, Op::STORE_ATTR_DICT),
                (Some(SLOT_NAMES), Op::LOAD_ATTR_SLOT, Op::STORE_ATTR_SLOT),
            ] {
                for width in [Width::Narrow, Width::Wide] {
                    let mut vm = interpreter(config(driver, step, true), mode);
                    let ty = class(&mut vm, "Storage", slots);
                    let object = instance(&mut vm, ty);
                    put(&mut vm, object, "x", int(0));
                    let (get, get_at, _) = reader(&mut vm, "x", width);
                    let (set, set_at, _) = writer(&mut vm, "x", width);
                    let canonical = get.code().canon().to_vec();
                    for value in 0..WARM {
                        assert_eq!(
                            invoke(&mut vm, set, &[object, int(value)], &[]).expect("store"),
                            int(value)
                        );
                        assert_eq!(read(&mut vm, get, object), int(value));
                    }
                    if mode == Quicken::On {
                        assert_eq!(execution(get, get_at), load_op);
                        assert_eq!(execution(set, set_at), store_op);
                    } else if mode == Quicken::Off {
                        assert_eq!(execution(get, get_at), Op::LOAD_ATTR);
                        assert_eq!(execution(set, set_at), Op::STORE_ATTR);
                    }
                    assert_eq!(get.code().canon(), canonical);
                    assert_mode(&vm, mode);
                    let other = instance(&mut vm, ty);
                    assert_eq!(
                        invoke(&mut vm, set, &[other, int(91)], &[])
                            .expect("first store on another instance"),
                        int(91)
                    );
                    assert_eq!(read(&mut vm, get, other), int(91));
                    assert_eq!(vm.rt.th.depth, 0);
                }
            }
        }
    }
}

#[test]
fn class_values_shadowing_materialization_and_namespace_replacement_invalidate_guards() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let ty = class(&mut vm, "ClassValue", None);
            put(&mut vm, ty, "x", int(10));
            let object = instance(&mut vm, ty);
            let (get, at, site) = reader(&mut vm, "x", Width::Narrow);
            warm_read(&mut vm, get, object, int(10));
            if mode == Quicken::On {
                assert_eq!(execution(get, at), Op::LOAD_ATTR_CLASS);
            }
            assert_mode(&vm, mode);
            put(&mut vm, object, "x", int(22));
            warm_read(&mut vm, get, object, int(22));
            if mode == Quicken::On {
                assert_eq!(execution(get, at), Op::LOAD_ATTR_DICT);
                assert_eq!(get.code().attr_sites()[site].aux_version, 0);
            }
            let namespace = get_attr_dict(&mut vm, object);
            warm_read(&mut vm, get, object, int(22));
            if mode == Quicken::On {
                assert_ne!(get.code().attr_sites()[site].aux_version, 0);
            }
            let key = intern::intern_static(&mut vm.rt, "x").expect("key");
            dict::setitem(&mut vm.rt, namespace, key, int(33)).expect("value update");
            assert_eq!(read(&mut vm, get, object), int(33));
            let replacement = dict::new(&mut vm.rt).expect("replacement");
            dict::setitem(
                &mut vm.rt,
                Gc::<Dict>::downcast(replacement).expect("dict"),
                key,
                int(44),
            )
            .expect("value");
            put(&mut vm, object, "__dict__", replacement);
            warm_read(&mut vm, get, object, int(44));
            let (set, _, _) = writer(&mut vm, "x", Width::Narrow);
            for value in 0..WARM {
                invoke(&mut vm, set, &[object, int(value)], &[]).expect("dictionary overwrite");
            }
            assert_eq!(read(&mut vm, get, object), int(WARM - 1));
            if mode == Quicken::On {
                assert!(vm.cache_stats().expect("stats").kinds[SiteKind::Attr as usize].misses > 0);
            }
        }
    }
}
fn get_attr_dict(vm: &mut VmThread, object: Value) -> Gc<Dict> {
    Gc::<Dict>::downcast(get(vm, object, "__dict__")).expect("dict")
}

fn read_handler(vm: &mut VmThread, name: &'static str) -> (Gc<Function>, usize) {
    let mut unit = function_unit(
        "read_or_old",
        &["object", "old"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::LOAD_ATTR, 1, 0, 0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.names.push(name.into());
    unit.sites.attr.push(NameIdx::new(2));
    unit.exceptions.push(ExceptionEntry {
        start: 1,
        end: 2,
        target: 2,
        exc_dst: 2,
    });
    (make_function(vm, &unit), 1)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn property_get(_rt: &mut Rt, _module: Value, _object: Value) -> PyResult<Value> {
    Ok(int(77))
}
static PROPERTY_GET: MethodDef = MethodDef::method("property_get", NativeFn::OneArg(property_get));

#[test]
fn slot_unbound_descriptor_replacement_and_class_assignment_take_canonical_paths() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let ty = class(&mut vm, "Slots", Some(&["x"]));
            let object = instance(&mut vm, ty);
            put(&mut vm, object, "x", int(1));
            let original_slot = get(&mut vm, ty, "x");
            let (get, at) = read_handler(&mut vm, "x");
            for _ in 0..WARM {
                assert_eq!(
                    invoke(&mut vm, get, &[object, int(999)], &[]).expect("read"),
                    int(1)
                );
            }
            if mode == Quicken::On {
                assert_eq!(execution(get, at), Op::LOAD_ATTR_SLOT);
            }
            delete(&mut vm, object, "x");
            assert_eq!(
                invoke(&mut vm, get, &[object, int(999)], &[]).expect("caught unbound slot"),
                int(999)
            );
            put(&mut vm, object, "x", int(2));
            let getter =
                descr::new_native_function(&mut vm.rt, &PROPERTY_GET, Value::NONE).expect("getter");
            let property_type = vm.rt.ty(BuiltinType::Property);
            let property = typeops::call_type(&mut vm.rt, property_type, &[getter], Value::NONE)
                .expect("property");
            put(&mut vm, ty, "x", property);
            for _ in 0..32 {
                assert_eq!(
                    invoke(&mut vm, get, &[object, int(999)], &[]).expect("property"),
                    int(77)
                );
            }
            put(&mut vm, ty, "x", original_slot);
            assert_eq!(
                invoke(&mut vm, get, &[object, int(999)], &[]).expect("restored slot"),
                int(2)
            );
            let other_ty = class(&mut vm, "OtherSlots", Some(&["x"]));
            put(&mut vm, object, "__class__", other_ty);
            assert_eq!(
                invoke(&mut vm, get, &[object, int(999)], &[]).expect("changed class"),
                int(2)
            );
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn fallback(_rt: &mut Rt, _object: Value, _name: Value) -> PyResult<Value> {
    Ok(int(88))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn override_get(_rt: &mut Rt, _object: Value, _name: Value) -> PyResult<Value> {
    Ok(int(99))
}
static FALLBACK: MethodDef = MethodDef::method("__getattr__", NativeFn::OneArg(fallback));
static OVERRIDE_GET: MethodDef =
    MethodDef::method("__getattribute__", NativeFn::OneArg(override_get));
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn descriptor_get(_rt: &mut Rt, _descriptor: Value, _args: &[Value]) -> PyResult<Value> {
    Ok(int(60))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn descriptor_set(_rt: &mut Rt, _descriptor: Value, _args: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}
static DESC_GET: MethodDef = MethodDef::method(
    "__get__",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: descriptor_get,
    },
);
static DESC_SET: MethodDef = MethodDef::method(
    "__set__",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: descriptor_set,
    },
);

#[test]
fn later_getattr_getattribute_and_mutable_descriptor_types_never_return_stale_values() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let ty = class(&mut vm, "Dynamic", None);
            let object = instance(&mut vm, ty);
            put(&mut vm, object, "x", int(1));
            let (get, _, _) = reader(&mut vm, "x", Width::Narrow);
            warm_read(&mut vm, get, object, int(1));
            let fallback = native_method(&mut vm, ty, &FALLBACK);
            put(&mut vm, ty, "__getattr__", fallback);
            assert_eq!(read(&mut vm, get, object), int(1));
            delete(&mut vm, object, "x");
            for _ in 0..32 {
                assert_eq!(read(&mut vm, get, object), int(88));
            }
            let override_get = native_method(&mut vm, ty, &OVERRIDE_GET);
            put(&mut vm, ty, "__getattribute__", override_get);
            assert_eq!(read(&mut vm, get, object), int(99));

            let descriptor_type = class(&mut vm, "MutableDescriptor", None);
            let get_method = native_method(&mut vm, descriptor_type, &DESC_GET);
            put(&mut vm, descriptor_type, "__get__", get_method);
            let descriptor = instance(&mut vm, descriptor_type);
            let owner = class(&mut vm, "DescriptorOwner", None);
            put(&mut vm, owner, "x", descriptor);
            let object = instance(&mut vm, owner);
            put(&mut vm, object, "x", int(12));
            let (get, at, _) = reader(&mut vm, "x", Width::Narrow);
            warm_read(&mut vm, get, object, int(12));
            assert_eq!(
                execution(get, at),
                Op::LOAD_ATTR,
                "mutable descriptor classes cannot be cached as instance-value hits"
            );
            let owner_version = vm.rt.type_of(object).version.get();
            let setter = native_method(&mut vm, descriptor_type, &DESC_SET);
            put(&mut vm, descriptor_type, "__set__", setter);
            assert_eq!(
                vm.rt.type_of(object).version.get(),
                owner_version,
                "descriptor mutation doesn't modify the owner's version"
            );
            assert_eq!(read(&mut vm, get, object), int(60));
        }
    }
}

#[test]
fn class_receivers_inherited_values_and_module_entries_guard_every_owner() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let base = class(&mut vm, "Base", Some(&[]));
            put(&mut vm, base, "x", int(5));
            let child = derive(&mut vm, "Child", base, Some(&[]));
            let (get, at, _) = reader(&mut vm, "x", Width::Narrow);
            warm_read(&mut vm, get, child, int(5));
            if mode == Quicken::On {
                assert_eq!(execution(get, at), Op::LOAD_ATTR_CLASS);
            }
            put(&mut vm, base, "x", int(6));
            assert_eq!(read(&mut vm, get, child), int(6));
            let name = intern::intern_static(&mut vm.rt, "cache_module").expect("name");
            let object = module::new(&mut vm.rt, name).expect("module").value(&vm.rt);
            put(&mut vm, object, "x", int(8));
            let (get, at, _) = reader(&mut vm, "x", Width::Narrow);
            warm_read(&mut vm, get, object, int(8));
            if mode == Quicken::On {
                assert_eq!(execution(get, at), Op::LOAD_ATTR_MODULE);
            }
            let misses = vm.cache_stats().expect("stats").kinds[SiteKind::Attr as usize].misses;
            put(&mut vm, object, "x", int(9));
            assert_eq!(read(&mut vm, get, object), int(9));
            if mode == Quicken::On {
                assert_eq!(
                    vm.cache_stats().expect("stats").kinds[SiteKind::Attr as usize].misses,
                    misses
                );
            }
            delete(&mut vm, object, "x");
            assert_eq!(
                invoke(&mut vm, get, &[object], &[]).expect_err("deleted module field"),
                "AttributeError: module 'cache_module' has no attribute 'x'"
            );
            put(&mut vm, object, "x", int(10));
            assert_eq!(read(&mut vm, get, object), int(10));
            let ns = module::namespace(Gc::<module::Module>::downcast(object).expect("module"));
            let key = intern::intern_static(&mut vm.rt, "__dict__").expect("key");
            dict::setitem(&mut vm.rt, ns, key, int(123)).expect("namespace shadow");
            let (dict_reader, dict_at, _) = reader(&mut vm, "__dict__", Width::Narrow);
            let expected = ns.value(&vm.rt);
            warm_read(&mut vm, dict_reader, object, expected);
            assert_eq!(
                execution(dict_reader, dict_at),
                Op::LOAD_ATTR,
                "module data descriptors precede the namespace"
            );
        }
    }
}

#[test]
fn repeated_type_changes_despecialise_respecialise_and_eventually_disable() {
    for mode in MODES_QUICKEN {
        let mut vm = interpreter(config(vm::Driver::Match, false, true), mode);
        let ty = class(&mut vm, "Changing", Some(&[]));
        let object = instance(&mut vm, ty);
        let (get, at, site) = reader(&mut vm, "x", Width::Narrow);
        for value in 0..48 {
            put(&mut vm, ty, "x", int(value));
            assert_eq!(read(&mut vm, get, object), int(value));
        }
        let stats = vm.cache_stats().expect("stats").kinds[SiteKind::Attr as usize];
        match mode {
            Quicken::On => {
                assert_eq!(stats.specialised, u64::from(vm::quicken::MAX_RESPECS));
                assert_eq!(stats.disabled, 1);
                assert!(stats.despecialised >= 1);
                assert_eq!(
                    get.code().attr_sites()[site].state.counter,
                    vm::quicken::DISABLED
                );
                assert_eq!(execution(get, at), Op::LOAD_ATTR);
            }
            Quicken::Off => {
                assert_eq!(stats.specialised, 0);
                assert_eq!(stats.misses, 0);
            }
            Quicken::DeoptStress => {
                assert!(stats.specialised > 0);
                assert_eq!(stats.disabled, 0);
            }
        }
    }
}

#[test]
fn version_zero_is_never_installed_as_a_cache_guard() {
    let mut vm = interpreter(config(vm::Driver::Match, false, true), Quicken::On);
    let ty = class(&mut vm, "Exhausted", None);
    let object = instance(&mut vm, ty);
    put(&mut vm, object, "x", int(17));
    vm.rt.type_of(object).version.set(0);
    let (get, at, _) = reader(&mut vm, "x", Width::Narrow);
    warm_read(&mut vm, get, object, int(17));
    assert_eq!(execution(get, at), Op::LOAD_ATTR);
    let stats = vm.cache_stats().expect("stats").kinds[SiteKind::Attr as usize];
    assert_eq!(stats.specialised, 0);
    assert!(stats.failed > 0);
}

#[test]
fn module_class_assignment_and_inherited_data_descriptors_cannot_bypass_guards() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let name = intern::intern_static(&mut vm.rt, "changing_module").expect("name");
            let object = module::new(&mut vm.rt, name).expect("module").value(&vm.rt);
            put(&mut vm, object, "x", int(3));
            let (get, at, _) = reader(&mut vm, "x", Width::Narrow);
            warm_read(&mut vm, get, object, int(3));
            if mode == Quicken::On {
                assert_eq!(execution(get, at), Op::LOAD_ATTR_MODULE);
            }
            let module_base = vm.rt.ty(BuiltinType::Module).value(&vm.rt);
            let subtype = derive(&mut vm, "ChangedModule", module_base, None);
            let getter =
                descr::new_native_function(&mut vm.rt, &PROPERTY_GET, Value::NONE).expect("getter");
            let property_type = vm.rt.ty(BuiltinType::Property);
            let property = typeops::call_type(&mut vm.rt, property_type, &[getter], Value::NONE)
                .expect("property");
            put(&mut vm, subtype, "x", property);
            put(&mut vm, object, "__class__", subtype);
            for _ in 0..16 {
                assert_eq!(read(&mut vm, get, object), int(77));
            }
        }
    }
}

#[test]
fn exact_python_property_accessors_install_the_routed_frame_forms() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            for width in [Width::Narrow, Width::Wide] {
                let mut vm = interpreter(config(driver, step, true), mode);
                let ty = class(&mut vm, "PropertyOwner", None);
                let (getter, _, _) = reader(&mut vm, "_x", Width::Narrow);
                let (setter, _, _) = writer(&mut vm, "_x", Width::Narrow);
                let getter_value = getter.value(&vm.rt);
                let setter_value = setter.value(&vm.rt);
                let property_type = vm.rt.ty(BuiltinType::Property);
                let property = typeops::call_type(
                    &mut vm.rt,
                    property_type,
                    &[getter_value, setter_value],
                    Value::NONE,
                )
                .expect("property");
                put(&mut vm, ty, "x", property);
                let object = instance(&mut vm, ty);
                put(&mut vm, object, "_x", int(0));
                let (read, read_at, read_site) = reader(&mut vm, "x", width);
                let (write, write_at, write_site) = writer(&mut vm, "x", width);
                for value in 0..WARM {
                    assert_eq!(
                        invoke(&mut vm, write, &[object, int(value)], &[]).expect("property store"),
                        int(value)
                    );
                    assert_eq!(
                        invoke(&mut vm, read, &[object], &[]).expect("property load"),
                        int(value)
                    );
                }
                if mode == Quicken::On {
                    assert_eq!(execution(read, read_at), Op::LOAD_ATTR_PROPERTY);
                    assert_eq!(execution(write, write_at), Op::STORE_ATTR_PROPERTY);
                    assert_eq!(read.code().attr_sites()[read_site].cached, getter_value);
                    assert_eq!(write.code().attr_sites()[write_site].cached, setter_value);
                } else if mode == Quicken::Off {
                    assert_eq!(execution(read, read_at), Op::LOAD_ATTR);
                    assert_eq!(execution(write, write_at), Op::STORE_ATTR);
                }
                assert_mode(&vm, mode);
                // A function's arity may change without changing the receiver's type.
                let replacement = make_function(
                    &mut vm,
                    &function_unit(
                        "changed_getter",
                        &["self", "required"],
                        vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 1, 0)],
                    ),
                );
                vm::function::set_code(&mut vm, getter, replacement.code()).expect("replace");
                assert_eq!(
                    invoke(&mut vm, read, &[object], &[]).expect_err("accessor arity changed"),
                    "TypeError: read_attr() missing 1 required positional argument: 'required'"
                );
            }
        }
    }
}

fn add_function(vm: &mut VmThread, name: &'static str, params: &[&str], add: i16) -> Gc<Function> {
    let value = params.len() - 1;
    let temp = params.len();
    make_function(
        vm,
        &function_unit(
            name,
            params,
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_SMALLINT, temp as u8, add as u16),
                Ins::abc(Op::ADDVV, value as u8, value as u8, temp as u8),
                Ins::ad(Op::RETURN, value as u8, 0),
            ],
        ),
    )
}
fn method_caller(vm: &mut VmThread) -> (Gc<Function>, usize) {
    let mut unit = function_unit(
        "invoke",
        &["object", "value"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::MOVE, 8, 0),
            Ins::ad(Op::MOVE, 9, 1),
            Ins::abc(Op::LOAD_METHOD, 6, 8, 0),
            Ins::abc(Op::CALL_METHOD, 0, 8, 1),
            Ins::x(0),
            Ins::ad(Op::RETURN, 0, 0),
        ],
    );
    unit.names.push("method".into());
    unit.sites.attr.push(NameIdx::new(2));
    unit.sites.call.push(CallSite { kwnames: None });
    unit.framesize = 12;
    (make_function(vm, &unit), 3)
}
#[derive(Clone, Copy)]
enum StageResult {
    Middle,
    Error(u8),
}
fn method_stager(vm: &mut VmThread, result: StageResult) -> Gc<Function> {
    let mut words = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::ad(Op::MOVE, 4, 1),
        Ins::ad(Op::MOVE, 5, 2),
        Ins::ad(Op::MOVE, 6, 0),
        Ins::abc(Op::LOAD_METHOD, 4, 6, 0),
    ];
    match result {
        StageResult::Middle => words.push(Ins::ad(Op::RETURN, 5, 0)),
        StageResult::Error(output) => words.extend([
            Ins::ad(Op::RETURN_NONE, 0, 0),
            Ins::ad(Op::RETURN, output, 0),
        ]),
    }
    let mut unit = function_unit("stage_or_old", &["object", "old", "sentinel"], words);
    unit.names.push("method".into());
    unit.sites.attr.push(NameIdx::new(3));
    if matches!(result, StageResult::Error(_)) {
        unit.exceptions.push(ExceptionEntry {
            start: 4,
            end: 5,
            target: 6,
            exc_dst: 7,
        });
    }
    unit.framesize = 12;
    make_function(vm, &unit)
}

#[test]
fn method_cache_stages_the_unbound_pair_and_respects_instance_function_replacement() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let ty = class(&mut vm, "Methods", None);
            let method = add_function(&mut vm, "method", &["self", "value"], 1);
            let method_value = method.value(&vm.rt);
            put(&mut vm, ty, "method", method_value);
            let object = instance(&mut vm, ty);
            let (caller, at) = method_caller(&mut vm);
            for value in 0..WARM {
                assert_eq!(
                    invoke(&mut vm, caller, &[object, int(value)], &[]).expect("method call"),
                    int(value + 1)
                );
            }
            if mode == Quicken::On {
                assert_eq!(execution(caller, at), Op::LOAD_METHOD_FUNC);
                assert_eq!(caller.code().attr_sites()[0].cached, method_value);
            } else if mode == Quicken::Off {
                assert_eq!(execution(caller, at), Op::LOAD_METHOD);
            }
            assert_mode(&vm, mode);
            let replacement = add_function(&mut vm, "replacement", &["value"], 100).value(&vm.rt);
            let materialized = instance(&mut vm, ty);
            get_attr_dict(&mut vm, materialized);
            put(&mut vm, materialized, "method", replacement);
            assert_eq!(
                invoke(&mut vm, caller, &[materialized, int(7)], &[])
                    .expect("materialized NO_SELF shadow"),
                int(107)
            );
            assert_eq!(
                invoke(&mut vm, caller, &[object, int(7)], &[])
                    .expect("unshadowed inline receiver"),
                int(8)
            );
            put(&mut vm, object, "method", replacement);
            for value in 0..32 {
                assert_eq!(
                    invoke(&mut vm, caller, &[object, int(value)], &[]).expect("NO_SELF shadow"),
                    int(value + 100)
                );
            }
            delete(&mut vm, object, "method");
            assert_eq!(
                invoke(&mut vm, caller, &[object, int(9)], &[]).expect("original method"),
                int(10)
            );
        }
    }
}

#[test]
fn method_cache_failure_writes_neither_output_and_never_touches_the_middle_slot() {
    for (driver, step) in MODES {
        for mode in MODES_QUICKEN {
            let mut vm = interpreter(config(driver, step, true), mode);
            let ty = class(&mut vm, "Staged", None);
            let method = add_function(&mut vm, "method", &["self", "value"], 1).value(&vm.rt);
            put(&mut vm, ty, "method", method);
            let object = instance(&mut vm, ty);
            let middle = method_stager(&mut vm, StageResult::Middle);
            for _ in 0..WARM {
                assert_eq!(
                    invoke(&mut vm, middle, &[object, int(111), int(222)], &[])
                        .expect("middle slot"),
                    int(222)
                );
            }
            let functions = [
                method_stager(&mut vm, StageResult::Error(4)),
                method_stager(&mut vm, StageResult::Error(5)),
                method_stager(&mut vm, StageResult::Error(6)),
            ];
            for function in functions {
                for _ in 0..WARM {
                    assert_eq!(
                        invoke(&mut vm, function, &[object, int(111), int(222)], &[])
                            .expect("warm stage"),
                        Value::NONE
                    );
                }
            }
            delete(&mut vm, ty, "method");
            for (function, expected) in functions.into_iter().zip([int(111), int(222), object]) {
                assert_eq!(
                    invoke(&mut vm, function, &[object, int(111), int(222)], &[])
                        .expect("caught missing method"),
                    expected
                );
            }
        }
    }
}
