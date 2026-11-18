//! CPython 3.14.6 reductions and owned-allocation sizes for mapping families.

mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::compare;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::hashing;
use objects::int;
use objects::list::{self, List};
use objects::repr;
use objects::set::{self, Set};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt};

const fn i(value: i64) -> Value {
    Value::int(value).expect("small test integer")
}

fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let method = attribute::getattr(rt, this, name)?;
    call::call(rt, method, args, Value::NONE)
}

fn namespace(rt: &mut Rt) -> Gc<Dict> {
    Gc::<Dict>::downcast(dict::new(rt).expect("namespace")).expect("dict storage")
}

fn define(rt: &mut Rt, namespace: Gc<Dict>, name: &str, value: Value) {
    let name = string::from_str(rt, name).expect("name");
    dict::setitem(rt, namespace, name, value).expect("namespace entry");
}

fn make_class(rt: &mut Rt, name: &str, base: BuiltinType, ns: Gc<Dict>) -> Value {
    let name = string::from_str(rt, name).expect("class name");
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let ns = ns.value(rt);
    let metaclass = rt.ty(BuiltinType::Type);
    typeops::call_type(rt, metaclass, &[name, bases, ns], Value::NONE).expect("class")
}

fn instance(rt: &mut Rt, class: Value, args: &[Value]) -> Value {
    call::call(rt, class, args, Value::NONE).expect("instance")
}

fn item(value: Value, index: usize) -> Value {
    tuple::item(
        Gc::<Tuple>::downcast(value).expect("reduction tuple"),
        index,
    )
}

fn text_repr(rt: &mut Rt, value: Value) -> String {
    support::text(repr::repr(rt, value).expect("repr"))
}

fn sizeof(rt: &mut Rt, value: Value) -> usize {
    let result = method(rt, value, "__sizeof__", &[]).expect("sizeof");
    usize::try_from(int::to_i64(result).expect("size integer")).expect("nonnegative size")
}

fn expect_error<T>(rt: &mut Rt, result: PyResult<T>, class: Exc, message: &str) {
    assert!(result.is_err());
    assert!(rt.pending_matches(class));
    assert_eq!(
        support::describe_pending(rt),
        format!("{}: {message}", rt.ty(class.builtin()).display_name())
    );
    rt.clear_exception();
}

fn builtin_iter(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    container::iter(rt, value)
}

fn slot_names(rt: &mut Rt, _this: Value, class: Value) -> PyResult<Value> {
    let name = rt.name(Name::Slots);
    let slots = attribute::getattr_opt(rt, class, name)?;
    let values = list::from_slice(rt, &[])?;
    if let Some(slots) = slots {
        list::extend(
            rt,
            Gc::<List>::downcast(values).expect("slot names list"),
            slots,
        )?;
    }
    Ok(values)
}

fn newobj(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let name = rt.name(Name::New);
    let new = attribute::getattr(rt, args[0], name)?;
    call::call(rt, new, args, Value::NONE)
}

static ITER: MethodDef = MethodDef::method("iter", NativeFn::OneArg(builtin_iter));
static SLOT_NAMES: MethodDef = MethodDef::method("_slotnames", NativeFn::OneArg(slot_names));
static NEWOBJ: MethodDef = MethodDef::method(
    "__newobj__",
    NativeFn::Positional {
        min: 1,
        max: NativeFn::VARARGS,
        f: newobj,
    },
);

// These object tests have no VM or module loader. The hook supplies the actual operations
// reductions need, using native functions rather than fake reconstruction results.
fn import_hook(rt: &mut Rt, name: Value) -> PyResult<Value> {
    let ns = namespace(rt);
    match support::text(name).as_str() {
        "builtins" => {
            let iter = descr::new_native_function(rt, &ITER, Value::NONE)?;
            define(rt, ns, "iter", iter);
        }
        "copyreg" => {
            let slot_names = descr::new_native_function(rt, &SLOT_NAMES, Value::NONE)?;
            let newobj = descr::new_native_function(rt, &NEWOBJ, Value::NONE)?;
            define(rt, ns, "_slotnames", slot_names);
            define(rt, ns, "__newobj__", newobj);
        }
        name => return Err(rt.raise(Exc::ImportError, format!("No module named '{name}'"))),
    }
    let class = make_class(rt, "ReductionModule", BuiltinType::Object, ns);
    call::call(rt, class, &[], Value::NONE)
}

fn runtime() -> support::Runtime {
    let mut runtime = support::Runtime::new();
    runtime.set_import_hook(import_hook);
    runtime
}

#[test]
fn set_reductions_use_the_actual_type_list_arguments_and_instance_state() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    for base in [BuiltinType::Set, BuiltinType::FrozenSet] {
        let values = tuple::from_slice(rt, &[i(1), i(2)]).expect("elements");
        let ty = rt.ty(base);
        let exact = typeops::call_type(rt, ty, &[values], Value::NONE).expect("exact container");
        for name in ["__reduce__", "__reduce_ex__"] {
            let protocol = [i(2)];
            let args = if name == "__reduce_ex__" {
                &protocol[..]
            } else {
                &[]
            };
            let reduced = method(rt, exact, name, args).expect("set reduction");
            assert_eq!(
                tuple::len(Gc::<Tuple>::downcast(reduced).expect("tuple")),
                3
            );
            assert_eq!(item(reduced, 0), ty.value(rt));
            assert_eq!(text_repr(rt, item(item(reduced, 1), 0)), "[1, 2]");
            assert_eq!(item(reduced, 2), Value::NONE);
            let rebuilt = call::call(
                rt,
                item(reduced, 0),
                &[item(item(reduced, 1), 0)],
                Value::NONE,
            )
            .expect("reconstruction");
            assert!(compare::eq(rt, exact, rebuilt).expect("reconstructed contents"));
        }
        let ns = namespace(rt);
        let class = make_class(rt, "StatefulSet", base, ns);
        let value = instance(rt, class, &[values]);
        let tag = string::from_str(rt, "tag").expect("attribute");
        attribute::setattr(rt, value, tag, i(3)).expect("instance dict state");
        let reduced = method(rt, value, "__reduce_ex__", &[i(2)]).expect("subclass reduction");
        assert_eq!(item(reduced, 0), class);
        let state = item(reduced, 2);
        let dict_name = rt.name(Name::Dict);
        assert_eq!(
            state,
            attribute::getattr(rt, value, dict_name).expect("state is the instance dictionary")
        );
        assert_eq!(
            dict::lookup(rt, Gc::<Dict>::downcast(state).expect("state dict"), tag).expect("tag"),
            Some(i(3))
        );
        let name = string::from_str(rt, "__getnewargs__").expect("missing method name");
        assert_eq!(
            attribute::getattr_opt(rt, value, name).expect("no builtin newargs hook"),
            None
        );
    }
    runtime.verify_heap();
}

#[test]
fn set_reduction_includes_set_slot_members_and_keeps_the_real_subtype() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    for base in [BuiltinType::Set, BuiltinType::FrozenSet] {
        let ns = namespace(rt);
        let slot = string::from_str(rt, "slot").expect("slot name");
        let slots = tuple::from_slice(rt, &[slot]).expect("slots");
        let names = list::from_slice(rt, &[slot]).expect("cached slot names");
        define(rt, ns, "__slots__", slots);
        define(rt, ns, "__slotnames__", names);
        let class = make_class(rt, "SlottedSet", base, ns);
        let value = instance(rt, class, &[]);
        attribute::setattr(rt, value, slot, i(4)).expect("slot state");
        assert_eq!(sizeof(rt, value), typeops::allocation_size(rt, value));
        let reduced = method(rt, value, "__reduce__", &[]).expect("slotted reduction");
        assert_eq!(item(reduced, 0), class);
        let state = item(reduced, 2);
        assert_eq!(item(state, 0), Value::NONE);
        let slots = Gc::<Dict>::downcast(item(state, 1)).expect("slot-state dict");
        assert_eq!(
            dict::lookup(rt, slots, slot).expect("saved slot"),
            Some(i(4))
        );
    }
}

fn custom_iter(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("callback state");
    let calls = dict::lookup(rt, state, i(1))?.unwrap_or(i(0)).as_int();
    dict::setitem(rt, state, i(1), i(calls + 1))?;
    let items = dict::lookup(rt, state, i(0))?.expect("custom elements");
    container::iter(rt, items)
}

fn custom_state(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("callback state");
    assert!(
        dict::lookup(rt, state, i(1))?
            .expect("iteration precedes state")
            .as_int()
            > 0
    );
    if let Some(value) = dict::lookup(rt, state, i(2))?
        && let Some(set) = Gc::<Set>::downcast(value)
    {
        set::add(rt, set, i(7))?;
    }
    Ok(i(999))
}

static CUSTOM_ITER: MethodDef = MethodDef::method("custom_iter", NativeFn::NoArgs(custom_iter));
static CUSTOM_STATE: MethodDef = MethodDef::method("custom_state", NativeFn::NoArgs(custom_state));

#[test]
fn set_reduce_honors_custom_iteration_and_getstate_and_snapshots_before_state_mutation() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    for base in [BuiltinType::Set, BuiltinType::FrozenSet] {
        let state = namespace(rt);
        let values = tuple::from_slice(rt, &[i(9), i(8)]).expect("custom elements");
        dict::setitem(rt, state, i(0), values).expect("elements state");
        let state_value = state.value(rt);
        let iter =
            descr::new_native_function(rt, &CUSTOM_ITER, state_value).expect("iterator override");
        let getstate =
            descr::new_native_function(rt, &CUSTOM_STATE, state_value).expect("state override");
        let ns = namespace(rt);
        define(rt, ns, "__iter__", iter);
        define(rt, ns, "__getstate__", getstate);
        let class = make_class(rt, "CustomSet", base, ns);
        let input = tuple::from_slice(rt, &[i(1), i(2)]).expect("actual elements");
        let value = instance(rt, class, &[input]);
        dict::setitem(rt, state, i(2), value).expect("state mutation target");
        let reduced = method(rt, value, "__reduce_ex__", &[i(2)]).expect("overriding protocols");
        assert_eq!(text_repr(rt, item(item(reduced, 1), 0)), "[9, 8]");
        assert_eq!(item(reduced, 2), i(999));
        if base == BuiltinType::Set {
            assert!(container::contains(rt, value, i(7)).expect("state callback mutated original"));
        }
    }
}

fn dictionary(rt: &mut Rt) -> Gc<Dict> {
    let dict = namespace(rt);
    for key in [1, 3, 5] {
        dict::setitem(rt, dict, i(key), i(key + 1)).expect("mapping entry");
    }
    dict
}

#[test]
fn every_dict_iterator_reduces_to_a_nonconsuming_forward_list_iterator() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    for reverse in [false, true] {
        for (view, forward, backward) in [
            ("keys", "[3, 5]", "[3, 1]"),
            ("values", "[4, 6]", "[4, 2]"),
            ("items", "[(3, 4), (5, 6)]", "[(3, 4), (1, 2)]"),
        ] {
            let dict = dictionary(rt);
            let value = dict.value(rt);
            let view = method(rt, value, view, &[]).expect("view");
            let iterator = if reverse {
                method(rt, view, "__reversed__", &[]).expect("reverse")
            } else {
                container::iter(rt, view).expect("forward")
            };
            container::next(rt, iterator).expect("consume one");
            let before = method(rt, iterator, "__length_hint__", &[]).expect("remaining");
            let reduced =
                method(rt, iterator, "__reduce_ex__", &[i(2)]).expect("iterator reduction");
            let remaining = item(item(reduced, 1), 0);
            assert_eq!(
                text_repr(rt, remaining),
                if reverse { backward } else { forward }
            );
            assert_eq!(
                method(rt, iterator, "__length_hint__", &[]).expect("not consumed"),
                before
            );
            let rebuilt = call::call(rt, item(reduced, 0), &[remaining], Value::NONE)
                .expect("reconstructed iterator");
            let rebuilt_list = list::from_slice(rt, &[]).expect("rebuilt snapshot");
            list::extend(
                rt,
                Gc::<List>::downcast(rebuilt_list).expect("list"),
                rebuilt,
            )
            .expect("rebuilt iteration");
            assert_eq!(
                text_repr(rt, rebuilt_list),
                if reverse { backward } else { forward }
            );
            let original_list = list::from_slice(rt, &[]).expect("original snapshot");
            list::extend(
                rt,
                Gc::<List>::downcast(original_list).expect("list"),
                iterator,
            )
            .expect("original still usable");
            assert_eq!(
                text_repr(rt, original_list),
                if reverse { backward } else { forward }
            );
            let reduced = method(rt, iterator, "__reduce__", &[]).expect("exhausted reduction");
            assert_eq!(text_repr(rt, item(item(reduced, 1), 0)), "[]");
        }
    }
}

#[test]
fn inherited_dict_reduction_keeps_its_item_iterator_and_defines_no_newargs() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let dict = dictionary(rt);
    let value = dict.value(rt);
    let reduced = method(rt, value, "__reduce_ex__", &[i(2)]).expect("inherited dict reduction");
    assert_eq!(
        tuple::len(Gc::<Tuple>::downcast(reduced).expect("tuple")),
        5
    );
    assert_eq!(
        item(item(reduced, 1), 0),
        rt.ty(BuiltinType::Dict).value(rt)
    );
    assert_eq!(item(reduced, 2), Value::NONE);
    assert_eq!(item(reduced, 3), Value::NONE);
    let items = list::from_slice(rt, &[]).expect("dict item snapshot");
    list::extend(
        rt,
        Gc::<List>::downcast(items).expect("list"),
        item(reduced, 4),
    )
    .expect("dict items");
    assert_eq!(text_repr(rt, items), "[(1, 2), (3, 4), (5, 6)]");
    let newargs = rt.name(Name::GetNewArgs);
    assert_eq!(
        attribute::getattr_opt(rt, value, newargs).expect("no dict newargs hook"),
        None
    );
}

#[test]
fn dictionary_keys_changed_during_reduction_does_not_change_the_original_cursor() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let dict = dictionary(rt);
    let iterator = dict::iter(rt, dict).expect("iterator");
    assert_eq!(container::next(rt, iterator).expect("first"), Some(i(1)));
    dict::delitem(rt, dict, i(1)).expect("delete consumed key");
    dict::setitem(rt, dict, i(7), i(8)).expect("append replacement");
    let result = method(rt, iterator, "__reduce__", &[]);
    expect_error(
        rt,
        result,
        Exc::RuntimeError,
        "dictionary keys changed during iteration",
    );
    assert_eq!(
        method(rt, iterator, "__length_hint__", &[]).expect("original hint unchanged"),
        i(2)
    );
    assert_eq!(
        container::next(rt, iterator).expect("original cursor unchanged"),
        Some(i(3))
    );
}

#[test]
fn iterator_reduction_errors_leave_original_state_untouched() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    for reverse in [false, true] {
        let dict = dictionary(rt);
        let value = dict.value(rt);
        let iterator = if reverse {
            method(rt, value, "__reversed__", &[]).expect("reverse")
        } else {
            dict::iter(rt, dict).expect("forward")
        };
        container::next(rt, iterator).expect("first");
        dict::setitem(rt, dict, i(7), i(8)).expect("change size");
        let result = method(rt, iterator, "__reduce__", &[]);
        expect_error(
            rt,
            result,
            Exc::RuntimeError,
            "dictionary changed size during iteration",
        );
        dict::delitem(rt, dict, i(7)).expect("restore before next");
        assert_eq!(
            container::next(rt, iterator).expect("reduce did not make size error sticky"),
            Some(i(3))
        );
    }
    let value = set::new(rt).expect("set");
    let set = Gc::<Set>::downcast(value).expect("set storage");
    for key in 1..4 {
        set::add(rt, set, i(key)).expect("member");
    }
    let iterator = container::iter(rt, value).expect("iterator");
    container::next(rt, iterator).expect("first");
    set::add(rt, set, i(4)).expect("change size");
    let result = method(rt, iterator, "__reduce__", &[]);
    expect_error(
        rt,
        result,
        Exc::RuntimeError,
        "Set changed size during iteration",
    );
    method(rt, value, "remove", &[i(4)]).expect("restore");
    assert_eq!(
        container::next(rt, iterator).expect("original recovers"),
        Some(i(2))
    );
    let reduced = method(rt, iterator, "__reduce_ex__", &[i(2)]).expect("set iterator reduction");
    assert_eq!(text_repr(rt, item(item(reduced, 1), 0)), "[3]");
    assert_eq!(
        container::next(rt, iterator).expect("original unconsumed"),
        Some(i(3))
    );
    let reduced = method(rt, iterator, "__reduce__", &[]).expect("empty remaining snapshot");
    assert_eq!(text_repr(rt, item(item(reduced, 1), 0)), "[]");
    set::add(rt, set, i(4)).expect("mutate after snapshot, before actual exhaustion");
    let result = container::next(rt, iterator);
    expect_error(
        rt,
        result,
        Exc::RuntimeError,
        "Set changed size during iteration",
    );
}

#[test]
fn reductions_preserve_negative_length_hint_failures_without_consuming() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let value = set::new(rt).expect("set");
    let set = Gc::<Set>::downcast(value).expect("set storage");
    for key in 1..4 {
        set::add(rt, set, i(key)).expect("member");
    }
    let iterator = container::iter(rt, value).expect("iterator");
    container::next(rt, iterator).expect("first");
    method(rt, value, "remove", &[i(1)]).expect("delete consumed");
    set::add(rt, set, i(4)).expect("replace");
    for _ in 0..3 {
        container::next(rt, iterator).expect("extra yields");
    }
    let result = method(rt, iterator, "__reduce__", &[]);
    expect_error(
        rt,
        result,
        Exc::ValueError,
        "set_iterator.__length_hint__() must return a non-negative int",
    );
    assert_eq!(
        method(rt, iterator, "__length_hint__", &[]).expect("unchanged negative hint"),
        i(-1)
    );

    let dict = namespace(rt);
    for key in 0..5 {
        dict::setitem(rt, dict, i(key), i(key)).expect("entry");
    }
    dict::delitem(rt, dict, i(0)).expect("sparse prefix");
    dict::delitem(rt, dict, i(1)).expect("sparse prefix");
    let value = dict.value(rt);
    let iterator = method(rt, value, "__reversed__", &[]).expect("reverse");
    container::next(rt, iterator).expect("4");
    container::next(rt, iterator).expect("3");
    dict::clear(rt, dict);
    for key in 10..13 {
        dict::setitem(rt, dict, i(key), i(key)).expect("refill");
    }
    assert_eq!(container::next(rt, iterator).expect("12"), Some(i(12)));
    // CPython 3.15: an entry beyond the expected count is a keys change, and the iterator
    // is exhausted afterwards (it no longer over-produces into a negative length hint).
    let result = container::next(rt, iterator);
    expect_error(
        rt,
        result,
        Exc::RuntimeError,
        "dictionary keys changed during iteration",
    );
    let reduced = method(rt, iterator, "__reduce__", &[]).expect("exhausted reduction");
    let reduced = Gc::<Tuple>::downcast(reduced).expect("reduction tuple");
    let state = Gc::<Tuple>::downcast(tuple::item(reduced, 1)).expect("reduction arguments");
    assert_eq!(
        container::len(rt, tuple::item(state, 0)).expect("empty list"),
        0
    );
    assert_eq!(container::next(rt, iterator).expect("exhausted"), None);
}

#[test]
fn sizeof_counts_only_owned_tables_and_views_inherit_object_size_without_pickling_hooks() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let dict = namespace(rt);
    let value = dict.value(rt);
    let base = typeops::allocation_size(rt, value);
    assert_eq!(sizeof(rt, value), base);
    let keys = method(rt, value, "keys", &[]).expect("keys");
    let values = method(rt, value, "values", &[]).expect("values");
    let items = method(rt, value, "items", &[]).expect("items");
    for key in 0..200 {
        dict::setitem(rt, dict, i(key), i(key)).expect("grow dictionary");
    }
    // The table lives in one heap buffer the dict owns: at least two words per entry for
    // 200 entries, plus the index table, on top of the object itself.
    let grown = sizeof(rt, value);
    let tables = grown - base;
    assert!(
        tables >= 200 * 2 * size_of::<Value>() + 200,
        "{tables} table bytes"
    );
    dict::clear(rt, dict);
    assert_eq!(sizeof(rt, value), base, "clear drops the owned table");
    for key in 0..200 {
        dict::setitem(rt, dict, i(key), i(key)).expect("regrow dictionary");
    }
    assert_eq!(
        sizeof(rt, value),
        grown,
        "the same growth gives the same size"
    );
    for view in [keys, values, items] {
        assert_eq!(sizeof(rt, view), typeops::allocation_size(rt, view));
        let namespace = Gc::<Dict>::downcast(rt.type_of(view).dict.get()).expect("type namespace");
        let name = Gc::<Str>::downcast(rt.name(Name::Reduce)).expect("interned name");
        assert_eq!(
            dict::get_str(namespace, name),
            None,
            "dict views do not define __reduce__"
        );
        let result = method(rt, view, "__reduce_ex__", &[i(2)]);
        let expected = format!("cannot pickle '{}' object", rt.type_name(view));
        expect_error(rt, result, Exc::TypeError, &expected);
    }
    dict::clear(rt, dict);
    assert_eq!(sizeof(rt, value), base);

    let string_dict = namespace(rt);
    let string_value = string_dict.value(rt);
    let first = string::from_str(rt, "first").expect("string key");
    let second = string::from_str(rt, "second").expect("string key");
    let third = string::from_str(rt, "third").expect("string key");
    let string_base = typeops::allocation_size(rt, string_value);
    assert_eq!(sizeof(rt, string_value), string_base);
    for key in [first, second, third] {
        dict::setitem(rt, string_dict, key, Value::NONE).expect("string-only table");
    }
    // A key and a value per entry, at least.
    let string_size = sizeof(rt, string_value);
    assert!(
        string_size - string_base >= 3 * 2 * size_of::<Value>(),
        "{} string table bytes",
        string_size - string_base
    );
    dict::clear(rt, string_dict);
    assert_eq!(
        sizeof(rt, string_value),
        string_base,
        "clear drops the owned table"
    );
    for key in [first, second, third] {
        dict::setitem(rt, string_dict, key, Value::NONE).expect("string-only table again");
    }
    assert_eq!(
        sizeof(rt, string_value),
        string_size,
        "the same growth gives the same size"
    );
    dict::setitem(rt, string_dict, i(9), Value::NONE).expect("promote to general entries");
    assert!(sizeof(rt, string_value) > string_size);

    let value = set::new(rt).expect("set");
    let set = Gc::<Set>::downcast(value).expect("set storage");
    let base = typeops::allocation_size(rt, value);
    assert_eq!(sizeof(rt, value), base);
    for key in 0..200 {
        set::add(rt, set, i(key)).expect("grow set");
    }
    // At least one key word per entry for 200 entries.
    let grown = sizeof(rt, value);
    assert!(
        grown - base >= 200 * size_of::<Value>(),
        "{} set table bytes",
        grown - base
    );
    method(rt, value, "clear", &[]).expect("clear set");
    assert_eq!(sizeof(rt, value), base);
    for key in 0..200 {
        set::add(rt, set, i(key)).expect("regrow set");
    }
    assert_eq!(
        sizeof(rt, value),
        grown,
        "the same growth gives the same size"
    );
    method(rt, value, "clear", &[]).expect("clear set again");
    assert_eq!(sizeof(rt, value), base);
    let frozen_type = rt.ty(BuiltinType::FrozenSet);
    let empty = typeops::call_type(rt, frozen_type, &[], Value::NONE).expect("empty frozenset");
    assert_eq!(sizeof(rt, empty), typeops::allocation_size(rt, empty));
    let elements = tuple::from_slice(rt, &[i(1), i(2), i(3)]).expect("elements");
    let frozen = typeops::call_type(rt, frozen_type, &[elements], Value::NONE).expect("frozenset");
    let size = sizeof(rt, frozen);
    assert!(size > typeops::allocation_size(rt, frozen));
    hashing::hash(rt, frozen).expect("cache hash");
    assert_eq!(sizeof(rt, frozen), size);
    runtime.verify_heap();
}
