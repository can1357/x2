//! Mapping-only dict unpacking and iterable set unpacking, checked against CPython 3.14.6.

mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::repr;
use objects::set::{self, Set};
use objects::string;
use objects::tuple;
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

const fn i(value: i64) -> Value {
    Value::int(value).expect("small test integer")
}

fn dictionary(rt: &mut Rt) -> Gc<Dict> {
    Gc::<Dict>::downcast(dict::new(rt).expect("dictionary")).expect("dict storage")
}

fn get(rt: &mut Rt, state: Gc<Dict>, key: i64) -> PyResult<Value> {
    Ok(dict::lookup(rt, state, i(key))?.unwrap_or(i(0)))
}

fn increment(rt: &mut Rt, state: Gc<Dict>, key: i64) -> PyResult<()> {
    let count = get(rt, state, key)?.as_int();
    dict::setitem(rt, state, i(key), i(count + 1))
}

fn class(
    rt: &mut Rt,
    name: &str,
    base: BuiltinType,
    bindings: &[(&str, &'static MethodDef, Value)],
) -> Value {
    let namespace = dictionary(rt);
    for &(name, definition, state) in bindings {
        let name = string::from_str(rt, name).expect("attribute name");
        let function = descr::new_native_function(rt, definition, state).expect("native callback");
        dict::setitem(rt, namespace, name, function).expect("class attribute");
    }
    let name = string::from_str(rt, name).expect("class name");
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = namespace.value(rt);
    let metaclass = rt.ty(BuiltinType::Type);
    typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE).expect("class")
}

fn instance(rt: &mut Rt, class: Value) -> Value {
    call::call(rt, class, &[], Value::NONE).expect("instance")
}

fn expect_error<T>(rt: &mut Rt, result: PyResult<T>, class: Exc, message: &str) {
    assert!(result.is_err());
    assert!(
        rt.pending_matches(class),
        "{}",
        support::describe_pending(rt)
    );
    // A re-raised exception is already an instance (`describe_pending` shows only its class),
    // so the message is read from `str(exception)`.
    let exception = rt.take_exception();
    let text = repr::to_str(rt, exception).expect("exception str");
    assert_eq!(
        format!("{}: {}", rt.type_name(exception), support::text(text)),
        format!("{}: {message}", rt.ty(class.builtin()).display_name())
    );
    for name in ["__context__", "__cause__"] {
        let name = string::from_str(rt, name).expect("exception attribute");
        assert_eq!(
            attribute::getattr(rt, exception, name).expect("exception chaining"),
            Value::NONE
        );
    }
    let name = string::from_str(rt, "__suppress_context__").expect("suppress context name");
    assert_eq!(
        attribute::getattr(rt, exception, name).expect("context was cleared, not suppressed"),
        Value::FALSE
    );
}

static GETATTRIBUTE: MethodDef = MethodDef::method(
    "mapping_getattribute",
    NativeFn::OneArg(mapping_getattribute),
);
static KEYS: MethodDef = MethodDef::method("mapping_keys", NativeFn::NoArgs(mapping_keys));
static GETITEM: MethodDef = MethodDef::method("mapping_getitem", NativeFn::OneArg(mapping_getitem));
static ITER: MethodDef = MethodDef::method("mapping_iter", NativeFn::NoArgs(mapping_iter));

fn mapping_iter(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("mapping state");
    let keys = get(rt, state, 0)?;
    container::iter(rt, keys)
}

fn mapping_getattribute(rt: &mut Rt, state: Value, _name: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("mapping state");
    increment(rt, state, 2)?;
    match get(rt, state, 6)?.as_int() {
        1 => Err(rt.raise(Exc::AttributeError, "keys attribute failed")),
        2 => Err(rt.raise(Exc::ValueError, "keys attribute failed")),
        3 => Ok(Value::NONE),
        _ => get(rt, state, 9),
    }
}

fn mapping_keys(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("mapping state");
    increment(rt, state, 1)?;
    match get(rt, state, 4)?.as_int() {
        1 => return Err(rt.raise(Exc::AttributeError, "keys method failed")),
        2 => return Err(rt.raise(Exc::ValueError, "keys method failed")),
        3 => return Ok(i(1)),
        _ => {}
    }
    let keys = get(rt, state, 0)?;
    if get(rt, state, 7)? == Value::TRUE {
        container::iter(rt, keys)
    } else {
        Ok(keys)
    }
}

fn mapping_getitem(rt: &mut Rt, state: Value, key: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("mapping state");
    increment(rt, state, 3)?;
    let log = get(rt, state, 10)?;
    list::append(rt, Gc::<List>::downcast(log).expect("getitem log"), key)?;
    if key == i(2) {
        match get(rt, state, 5)?.as_int() {
            1 => return Err(rt.raise(Exc::AttributeError, "item failed")),
            2 => return Err(rt.raise(Exc::ValueError, "item failed")),
            3 => return Err(rt.raise(Exc::KeyError, "missing")),
            _ => {}
        }
    }
    if key == i(1) && get(rt, state, 8)? == Value::TRUE {
        dict::setitem(rt, state, i(8), Value::FALSE)?;
        let keys = get(rt, state, 0)?;
        list::append(
            rt,
            Gc::<List>::downcast(keys).expect("live keys list"),
            i(3),
        )?;
    }
    Ok(i(key.as_int() * 10))
}

fn mapping_state(rt: &mut Rt) -> Gc<Dict> {
    let state = dictionary(rt);
    let keys = list::from_slice(rt, &[i(1), i(2)]).expect("keys");
    dict::setitem(rt, state, i(0), keys).expect("keys state");
    let log = list::from_slice(rt, &[]).expect("getitem log");
    dict::setitem(rt, state, i(10), log).expect("log state");
    let state_value = state.value(rt);
    let keys_method = descr::new_native_function(rt, &KEYS, state_value).expect("keys method");
    dict::setitem(rt, state, i(9), keys_method).expect("keys method state");
    state
}

fn mapping(rt: &mut Rt) -> (Value, Gc<Dict>) {
    let state = mapping_state(rt);
    let state_value = state.value(rt);
    let class = class(
        rt,
        "MappingSource",
        BuiltinType::Object,
        &[
            ("__getattribute__", &GETATTRIBUTE, state_value),
            ("__getitem__", &GETITEM, state_value),
        ],
    );
    (instance(rt, class), state)
}

#[test]
fn mapping_unpack_never_falls_back_to_pairs_and_discards_attribute_error_context() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = dictionary(rt);
    let pair = tuple::from_slice(rt, &[i(1), i(10)]).expect("pair");
    let pairs = list::from_slice(rt, &[pair]).expect("iterable of pairs");
    for (source, name) in [(i(1), "int"), (Value::NONE, "NoneType"), (pairs, "list")] {
        let result = dict::update_mapping(rt, target, source);
        expect_error(
            rt,
            result,
            Exc::TypeError,
            &format!("'{name}' object is not a mapping"),
        );
    }
    assert_eq!(dict::len(target), 0);
    let source = dictionary(rt);
    dict::setitem(rt, source, i(1), i(10)).expect("source entry");
    let source_value = source.value(rt);
    dict::update_mapping(rt, target, source_value).expect("exact dictionary");
    let target_value = target.value(rt);
    dict::update_mapping(rt, target, target_value).expect("self update");
    assert_eq!(
        dict::lookup(rt, target, i(1)).expect("copied entry"),
        Some(i(10))
    );
}

#[test]
fn mapping_unpack_resolves_keys_once_and_distinguishes_live_lists_from_snapshots() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for return_iterator in [Value::FALSE, Value::TRUE] {
        let (source, state) = mapping(rt);
        dict::setitem(rt, state, i(7), return_iterator).expect("keys return mode");
        dict::setitem(rt, state, i(8), Value::TRUE)
            .expect("append to original keys during getitem");
        let target = dictionary(rt);
        dict::update_mapping(rt, target, source).expect("mapping-only update");
        assert_eq!(get(rt, state, 2).expect("attribute lookups"), i(1));
        assert_eq!(get(rt, state, 1).expect("keys calls"), i(1));
        let count = if return_iterator == Value::TRUE { 2 } else { 3 };
        assert_eq!(get(rt, state, 3).expect("getitem calls"), i(count));
        assert_eq!(dict::len(target), count as usize);
        let log = get(rt, state, 10).expect("getitem order log");
        for index in 0..count {
            assert_eq!(
                container::getitem(rt, log, i(index)).expect("ordered subscription"),
                i(index + 1)
            );
            assert_eq!(
                dict::lookup(rt, target, i(index + 1)).expect("mapped value"),
                Some(i((index + 1) * 10))
            );
        }
    }
}

#[test]
fn dict_subclasses_only_use_the_mapping_protocol_when_builtin_iteration_is_overridden() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for custom_iteration in [false, true] {
        let state = mapping_state(rt);
        let state_value = state.value(rt);
        let source_class = if custom_iteration {
            class(
                rt,
                "CustomDictIteration",
                BuiltinType::Dict,
                &[
                    ("__getattribute__", &GETATTRIBUTE, state_value),
                    ("__getitem__", &GETITEM, state_value),
                    ("__iter__", &ITER, state_value),
                ],
            )
        } else {
            class(
                rt,
                "DefaultDictIteration",
                BuiltinType::Dict,
                &[
                    ("__getattribute__", &GETATTRIBUTE, state_value),
                    ("__getitem__", &GETITEM, state_value),
                ],
            )
        };
        let source = instance(rt, source_class);
        let source_dict = Gc::<Dict>::downcast(source).expect("dict subclass storage");
        dict::setitem(rt, source_dict, i(1), i(111)).expect("stored value");
        dict::setitem(rt, source_dict, i(2), i(222)).expect("stored value");
        let target = dictionary(rt);
        dict::update_mapping(rt, target, source).expect("dict subclass unpack");
        let expected = if custom_iteration {
            [i(10), i(20)]
        } else {
            [i(111), i(222)]
        };
        assert_eq!(
            dict::lookup(rt, target, i(1)).expect("first value"),
            Some(expected[0])
        );
        assert_eq!(
            dict::lookup(rt, target, i(2)).expect("second value"),
            Some(expected[1])
        );
        assert_eq!(
            get(rt, state, 2).expect("keys attribute count"),
            i(i64::from(custom_iteration))
        );
        assert_eq!(
            get(rt, state, 3).expect("getitem count"),
            i(if custom_iteration { 2 } else { 0 })
        );
    }
}

#[test]
fn mapping_unpack_replaces_attribute_error_only_without_keys_and_not_other_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for stage in [6, 4, 5] {
        for mode in [1, 2] {
            let (source, state) = mapping(rt);
            dict::setitem(rt, state, i(stage), i(mode)).expect("callback error mode");
            let target = dictionary(rt);
            let result = dict::update_mapping(rt, target, source);
            if mode == 1 && stage == 6 {
                expect_error(
                    rt,
                    result,
                    Exc::TypeError,
                    "'MappingSource' object is not a mapping",
                );
            } else if mode == 1 {
                // CPython 3.15: with a `keys` attribute present, the error propagates.
                let message = if stage == 4 {
                    "keys method failed"
                } else {
                    "item failed"
                };
                expect_error(rt, result, Exc::AttributeError, message);
            } else {
                let message = match stage {
                    6 => "keys attribute failed",
                    4 => "keys method failed",
                    _ => "item failed",
                };
                expect_error(rt, result, Exc::ValueError, message);
            }
            // An `AttributeError` looks `keys` up once more (`PyObject_HasAttrWithError`).
            let lookups = if mode == 1 { 2 } else { 1 };
            assert_eq!(get(rt, state, 2).expect("keys lookups"), i(lookups));
            if stage == 5 {
                assert_eq!(
                    dict::lookup(rt, target, i(1)).expect("partial update"),
                    Some(i(10))
                );
            } else {
                assert_eq!(dict::len(target), 0);
            }
        }
    }
    for (stage, expected) in [
        (4, "MappingSource.keys() must return an iterable, not int"),
        (6, "'NoneType' object is not callable"),
    ] {
        let (source, state) = mapping(rt);
        dict::setitem(rt, state, i(stage), i(3)).expect("invalid keys mode");
        let target = dictionary(rt);
        let result = dict::update_mapping(rt, target, source);
        expect_error(rt, result, Exc::TypeError, expected);
    }
}

#[test]
fn mapping_unpack_preserves_key_error_after_partial_insertion() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let (source, state) = mapping(rt);
    dict::setitem(rt, state, i(5), i(3)).expect("KeyError mode");
    let target = dictionary(rt);
    let result = dict::update_mapping(rt, target, source);
    expect_error(rt, result, Exc::KeyError, "'missing'");
    assert_eq!(
        dict::lookup(rt, target, i(1)).expect("partial update"),
        Some(i(10))
    );
}

static HASH: MethodDef = MethodDef::method("count_hash", NativeFn::NoArgs(count_hash));
static EQUAL: MethodDef = MethodDef::method("mutate_source", NativeFn::OneArg(mutate_source));

fn count_hash(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("collision state");
    increment(rt, state, 2)?;
    Ok(i(0))
}

fn mutate_source(rt: &mut Rt, state: Value, _other: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("collision state");
    let action = get(rt, state, 1)?.as_int();
    dict::setitem(rt, state, i(1), i(0))?;
    let source = get(rt, state, 0)?;
    let source = Gc::<Dict>::downcast(source).expect("source dict");
    match action {
        1 => {
            let name = string::from_str(rt, "clear")?;
            let source_value = source.value(rt);
            let clear = attribute::getattr(rt, source_value, name)?;
            call::call(rt, clear, &[], Value::NONE)?;
        }
        2 => {
            dict::delitem(rt, source, i(9))?;
            dict::setitem(rt, source, i(10), i(99))?;
        }
        3 => dict::setitem(rt, source, i(9), i(99))?,
        4 => return Err(rt.raise(Exc::AttributeError, "equality failed")),
        5 => return Err(rt.raise(Exc::ValueError, "equality failed")),
        _ => {}
    }
    Ok(Value::FALSE)
}

fn collision_source(rt: &mut Rt) -> (Gc<Dict>, Gc<Dict>, Value, Value) {
    let source = dictionary(rt);
    let state = dictionary(rt);
    let source_value = source.value(rt);
    dict::setitem(rt, state, i(0), source_value).expect("source state");
    let state_value = state.value(rt);
    let class = class(
        rt,
        "UnpackKey",
        BuiltinType::Object,
        &[
            ("__hash__", &HASH, state_value),
            ("__eq__", &EQUAL, state_value),
        ],
    );
    let first = instance(rt, class);
    let second = instance(rt, class);
    dict::setitem(rt, source, second, i(20)).expect("source collision key");
    dict::setitem(rt, source, i(9), i(90)).expect("source future key");
    (source, state, first, second)
}

#[test]
fn empty_dict_unpack_copies_colliding_source_keys_without_equality_callbacks() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let (source, state, first, _) = collision_source(rt);
    dict::setitem(rt, source, first, i(10)).expect("second colliding source key");
    dict::setitem(rt, state, i(1), i(5)).expect("any equality callback would raise");
    let before = get(rt, state, 2).expect("hash count");
    let target = dictionary(rt);
    let source_value = source.value(rt);
    dict::update_mapping(rt, target, source_value).expect("direct empty-target copy");
    assert_eq!(dict::len(target), 3);
    assert_eq!(get(rt, state, 1).expect("equality did not run"), i(5));
    assert_eq!(get(rt, state, 2).expect("hash did not run"), before);
}

#[test]
fn exact_dict_unpack_uses_cached_hashes_and_checks_source_size_not_key_version() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for action in 0..6 {
        let (source, state, first, second) = collision_source(rt);
        let target = dictionary(rt);
        dict::setitem(rt, target, first, i(10)).expect("target collision key");
        let before = get(rt, state, 2).expect("hash count");
        dict::setitem(rt, state, i(1), i(action)).expect("arm equality callback");
        let source_value = source.value(rt);
        let result = dict::update_mapping(rt, target, source_value);
        match action {
            1 => expect_error(rt, result, Exc::RuntimeError, "dict mutated during update"),
            // CPython 3.15: a dict has `keys`, so the comparison's `AttributeError` propagates.
            4 => expect_error(rt, result, Exc::AttributeError, "equality failed"),
            5 => expect_error(rt, result, Exc::ValueError, "equality failed"),
            _ => {
                result.expect("same-size changes are tolerated");
                assert_eq!(get(rt, state, 2).expect("no rehashing source keys"), before);
                let mut cursor = 0;
                assert_eq!(dict::next_item(target, &mut cursor), Some((first, i(10))));
                assert_eq!(dict::next_item(target, &mut cursor), Some((second, i(20))));
                let tail = if action == 2 {
                    (i(10), i(99))
                } else if action == 3 {
                    (i(9), i(99))
                } else {
                    (i(9), i(90))
                };
                assert_eq!(dict::next_item(target, &mut cursor), Some(tail));
            }
        }
    }
    runtime.verify_heap();
}

#[test]
fn set_update_accepts_arbitrary_iterables_and_reuses_exact_container_hashes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let (source, state, first, second) = collision_source(rt);
    let source_value = source.value(rt);
    let exact_set = set::new(rt).expect("source set");
    let exact_set_object = Gc::<Set>::downcast(exact_set).expect("set storage");
    set::add(rt, exact_set_object, first).expect("source set key");
    let values = tuple::from_slice(rt, &[second]).expect("frozenset iterable");
    let frozen_type = rt.ty(BuiltinType::FrozenSet);
    let frozen = typeops::call_type(rt, frozen_type, &[values], Value::NONE).expect("frozenset");
    for source in [source_value, exact_set, frozen] {
        let before = get(rt, state, 2).expect("hash count");
        let target = set::new(rt).expect("target set");
        let target = Gc::<Set>::downcast(target).expect("set storage");
        set::update(rt, target, source).expect("cached-hash container update");
        assert_eq!(get(rt, state, 2).expect("no hash callbacks"), before);
    }
    let strings = dictionary(rt);
    let first = string::from_str(rt, "deleted").expect("string key");
    let second = string::from_str(rt, "live").expect("string key");
    dict::setitem(rt, strings, first, i(1)).expect("string-only source");
    dict::setitem(rt, strings, second, i(2)).expect("string-only source");
    dict::delitem(rt, strings, first).expect("source tombstone");
    let target = set::new(rt).expect("string target set");
    let target_object = Gc::<Set>::downcast(target).expect("set storage");
    let strings = strings.value(rt);
    set::update(rt, target_object, strings).expect("cached string-key source");
    assert_eq!(
        container::len(rt, target).expect("skip source tombstones"),
        1
    );
    assert!(container::contains(rt, target, second).expect("live string key"));
    let target = set::new(rt).expect("target set");
    let target_object = Gc::<Set>::downcast(target).expect("set storage");
    let values = list::from_slice(rt, &[i(1), i(2), i(2)]).expect("generic iterable");
    set::update(rt, target_object, values).expect("list iterable");
    let iterator = container::iter(rt, values).expect("iterator source");
    set::update(rt, target_object, iterator).expect("iterator source");
    assert_eq!(container::len(rt, target).expect("duplicates collapse"), 2);
    set::update(rt, target_object, target).expect("self update");
    for (source, name) in [(i(1), "int"), (Value::NONE, "NoneType")] {
        let result = set::update(rt, target_object, source);
        expect_error(
            rt,
            result,
            Exc::TypeError,
            &format!("'{name}' object is not iterable"),
        );
    }
    runtime.verify_heap();
}

#[test]
fn set_update_from_dict_uses_live_entries_without_a_size_change_iterator_guard() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for action in [1, 2, 3, 4] {
        let (source, state, first, second) = collision_source(rt);
        let target = set::new(rt).expect("target set");
        let target_object = Gc::<Set>::downcast(target).expect("set storage");
        set::add(rt, target_object, first).expect("target collision key");
        let before = get(rt, state, 2).expect("hash count");
        dict::setitem(rt, state, i(1), i(action)).expect("arm equality callback");
        let source_value = source.value(rt);
        let result = set::update(rt, target_object, source_value);
        if action == 4 {
            expect_error(rt, result, Exc::AttributeError, "equality failed");
        } else {
            result.expect("dict mutation during set update is tolerated");
            assert_eq!(get(rt, state, 2).expect("cached hashes"), before);
            assert_eq!(
                container::len(rt, target).expect("set size"),
                if action == 1 { 2 } else { 3 }
            );
            assert!(container::contains(rt, target, first).expect("first key"));
            assert!(
                container::contains(rt, target, second)
                    .expect("copied key remains alive after clear")
            );
            if action == 2 {
                assert!(container::contains(rt, target, i(10)).expect("appended key observed"));
            }
        }
    }
    runtime.verify_heap();
}
