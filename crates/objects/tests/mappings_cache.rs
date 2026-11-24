//! Dictionary cache guards: globally unique key versions, live entry loads, and stores.

mod support;

use std::collections::HashSet;

use abi::{GcFlags, Value};
use objects::attribute;
use objects::bytes;
use objects::call;
use objects::descr;
use objects::dict::{self, Dict};
use objects::int;
use objects::intern;
use objects::list;
use objects::string::{self, Str};
use objects::tuple;
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt};

const fn i(value: i64) -> Value {
    Value::int(value).expect("small cache-test integer")
}

fn new(rt: &mut Rt) -> Gc<Dict> {
    Gc::<Dict>::downcast(dict::new(rt).expect("dictionary")).expect("dict storage")
}

fn name(rt: &mut Rt, spelling: &'static str) -> (Value, Gc<Str>) {
    let value = intern::intern_static(rt, spelling).expect("interned key");
    (value, Gc::<Str>::downcast(value).expect("string key"))
}

fn method(rt: &mut Rt, dict: Gc<Dict>, spelling: &str, args: &[Value]) -> Value {
    let name = string::from_str(rt, spelling).expect("method name");
    let value = dict.value(rt);
    let callable = attribute::getattr(rt, value, name).expect("method");
    call::call(rt, callable, args, Value::NONE).expect("method call")
}

fn changed(rt: &mut Rt, dict: Gc<Dict>, before: u32, seen: &mut HashSet<u32>) {
    let current = dict::keys_version(rt, dict);
    assert_ne!(current, 0);
    assert_ne!(current, before);
    assert!(seen.insert(current), "a nonzero dict version was reused");
}

#[test]
fn cached_indices_load_live_values_and_store_with_barriers_in_both_layouts() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = new(rt);
    let (key, text) = name(rt, "cached_attribute");
    assert_eq!(dict::str_entry_index(dict, text), None);
    dict::setitem(rt, dict, key, i(10)).expect("string-only entry");
    let index = dict::str_entry_index(dict, text).expect("cached entry");
    let version = dict::keys_version(rt, dict);
    assert_ne!(version, 0);
    // SAFETY: index came from this dict and its recorded nonzero version still matches.
    assert_eq!(unsafe { dict::value_at(dict, index) }, i(10));
    let equal = string::from_str(rt, "cached_attribute").expect("equal, noninterned key");
    let equal = Gc::<Str>::downcast(equal).expect("str");
    assert_eq!(string::cached_hash(equal), None);
    assert_eq!(dict::str_entry_index(dict, equal), Some(index));
    dict::setitem(rt, dict, key, i(20)).expect("ordinary value replacement");
    assert_eq!(dict::keys_version(rt, dict), version);
    // SAFETY: value replacement does not change the matching nonzero key version.
    assert_eq!(unsafe { dict::value_at(dict, index) }, i(20));
    let payload = list::from_slice(rt, &[i(1), i(2)]).expect("heap value");
    // SAFETY: no key/storage change has happened since index/version were recorded.
    unsafe { dict::set_value_at(rt, dict, index, payload) };
    assert_eq!(dict::keys_version(rt, dict), version);
    rt.collect();
    // SAFETY: collection does not move the dict or change its key version.
    assert_eq!(unsafe { dict::value_at(dict, index) }, payload);
    assert_eq!(
        dict::lookup(rt, dict, key).expect("barriered stored value"),
        Some(payload)
    );

    dict::setitem(rt, dict, i(1), i(99)).expect("promote to general layout");
    assert_ne!(dict::keys_version(rt, dict), version);
    let index = dict::str_entry_index(dict, text).expect("re-specialize after promotion");
    let version = dict::keys_version(rt, dict);
    // SAFETY: refreshed index and nonzero version refer to the general entry layout.
    assert_eq!(unsafe { dict::value_at(dict, index) }, payload);
    let replacement = string::from_str(rt, "stored through a cache").expect("heap replacement");
    // SAFETY: this refreshed general-layout entry is still live under the same version.
    unsafe { dict::set_value_at(rt, dict, index, replacement) };
    assert_eq!(dict::keys_version(rt, dict), version);
    rt.collect();
    // SAFETY: the current nonzero version still equals the refreshed version.
    assert_eq!(unsafe { dict::value_at(dict, index) }, replacement);
    dict::delitem(rt, dict, key).expect("delete cached entry");
    assert_ne!(dict::keys_version(rt, dict), version);
    assert_eq!(dict::str_entry_index(dict, text), None);
    // The old index is deliberately never dereferenced after deletion invalidates its guard.
    runtime.verify_heap();
}

#[test]
fn cached_store_remembers_its_entry_until_a_rebuild_moves_it() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = new(rt);
    let (key, text) = name(rt, "card_key");
    dict::setitem(rt, dict, key, i(0)).expect("string table");
    rt.collect();

    let index = dict::str_entry_index(dict, text).expect("entry");
    assert_ne!(dict::keys_version(rt, dict), 0);
    // SAFETY: the key version is nonzero and the table is unchanged.
    unsafe { dict::set_value_at(rt, dict, index, i(1)) };
    dict::delitem(rt, dict, key).expect("delete heap key");
    assert!(
        dict.header().flags().contains(GcFlags::WATCH),
        "no new heap edge"
    );

    for n in 0..2048 {
        dict::setitem(rt, dict, i(n), i(n)).expect("fill general table");
    }
    dict::setitem(rt, dict, key, i(0)).expect("last entry");
    rt.collect();
    let index = dict::str_entry_index(dict, text).expect("last index");
    assert_ne!(dict::keys_version(rt, dict), 0);
    let payload = string::from_str(rt, "young cached value").expect("payload");
    // SAFETY: no key or layout change since the refreshed lookup.
    unsafe { dict::set_value_at(rt, dict, index, payload) };
    assert!(
        dict.header().flags().contains(GcFlags::WATCH),
        "sparse write"
    );
    rt.heap()
        .verify()
        .expect("cached slot is covered by its dirty card");

    assert!(dict::move_to_end(rt, dict, key, false).expect("move to first entry"));
    rt.heap()
        .verify()
        .expect("the moved value and new buffer are covered");
    rt.heap_mut().collect_young();
    assert_eq!(
        dict::lookup(rt, dict, key).expect("moved entry"),
        Some(payload)
    );
}

#[test]
fn deletion_reinsertion_resize_compaction_and_layout_reset_invalidate_positions() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = new(rt);
    let keys = [
        name(rt, "key_a"),
        name(rt, "key_b"),
        name(rt, "key_c"),
        name(rt, "key_d"),
        name(rt, "key_e"),
    ];
    let mut versions = HashSet::new();
    assert!(versions.insert(dict::keys_version(rt, dict)));
    for (index, &(key, _)) in keys.iter().enumerate() {
        let before = dict::keys_version(rt, dict);
        dict::setitem(rt, dict, key, i(index as i64)).expect("insert");
        changed(rt, dict, before, &mut versions);
    }
    let old_index = dict::str_entry_index(dict, keys[2].1).expect("third entry");
    assert_eq!(old_index, 2);
    for &(key, _) in &keys[..2] {
        let before = dict::keys_version(rt, dict);
        dict::delitem(rt, dict, key).expect("tombstone");
        changed(rt, dict, before, &mut versions);
    }
    let (next, _) = name(rt, "key_f");
    let before = dict::keys_version(rt, dict);
    dict::setitem(rt, dict, next, i(5)).expect("append-credit exhaustion compacts and resizes");
    changed(rt, dict, before, &mut versions);
    let index = dict::str_entry_index(dict, keys[2].1).expect("compacted entry");
    assert_eq!(index, 0);
    // SAFETY: freshly looked-up index belongs to this dict's current nonzero version.
    assert_eq!(unsafe { dict::value_at(dict, index) }, i(2));
    let before = dict::keys_version(rt, dict);
    dict::setitem(rt, dict, keys[0].0, i(9)).expect("deleted key reinserted at end");
    changed(rt, dict, before, &mut versions);
    assert_eq!(dict::str_entry_index(dict, keys[0].1), Some(4));
    let before = dict::keys_version(rt, dict);
    dict::setitem(rt, dict, i(100), i(100)).expect("general promotion");
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    dict::clear(rt, dict);
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    dict::clear(rt, dict);
    assert_eq!(
        dict::keys_version(rt, dict),
        before,
        "a second clear changes neither keys nor storage"
    );
    dict::setitem(rt, dict, keys[0].0, i(10)).expect("string layout after clear");
    changed(rt, dict, before, &mut versions);
    let index = dict::str_entry_index(dict, keys[0].1).expect("new string entry");
    // SAFETY: this new index was recorded after the general-to-string reset.
    assert_eq!(unsafe { dict::value_at(dict, index) }, i(10));
}

#[test]
fn every_public_mutation_route_assigns_key_versions_only_when_structure_changes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = new(rt);
    let other = new(rt);
    let mut versions = HashSet::new();
    assert!(versions.insert(dict::keys_version(rt, dict)));
    assert!(versions.insert(dict::keys_version(rt, other)));
    let (a, a_text) = name(rt, "name_a");
    let (b, _) = name(rt, "name_b");
    let hash = string::hash(rt, a_text);
    let before = dict::keys_version(rt, dict);
    dict::setitem_known_hash(rt, dict, a, i(1), hash).expect("known-hash insertion");
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    dict::setitem_known_hash(rt, dict, a, i(2), hash).expect("known-hash overwrite");
    assert_eq!(dict::keys_version(rt, dict), before);
    method(rt, dict, "setdefault", &[a, i(3)]);
    assert_eq!(dict::keys_version(rt, dict), before);
    method(rt, dict, "setdefault", &[b, i(3)]);
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    assert!(!dict::delitem_if(rt, dict, b, |_, _| false).expect("conditional retain"));
    assert_eq!(dict::keys_version(rt, dict), before);
    assert!(dict::delitem_if(rt, dict, b, |_, _| true).expect("conditional delete"));
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    assert_eq!(
        dict::pop_known_hash(rt, dict, a, hash).expect("known-hash delete"),
        Some(i(2))
    );
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    assert_eq!(dict::pop_known_hash(rt, dict, a, hash).expect("miss"), None);
    assert_eq!(dict::keys_version(rt, dict), before);
    dict::clear(rt, dict);
    changed(rt, dict, before, &mut versions);

    dict::setitem(rt, other, a, i(10)).expect("update source");
    let source = other.value(rt);
    let before = dict::keys_version(rt, dict);
    dict::update_mapping(rt, dict, source).expect("empty-target raw copy");
    changed(rt, dict, before, &mut versions);
    assert_ne!(dict::keys_version(rt, dict), dict::keys_version(rt, other));
    let before = dict::keys_version(rt, dict);
    dict::update_mapping(rt, dict, source).expect("value-only update");
    assert_eq!(dict::keys_version(rt, dict), before);
    dict::setitem(rt, other, b, i(20)).expect("additional source key");
    dict::update_mapping(rt, dict, source).expect("update adding a key");
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    method(rt, dict, "popitem", &[]);
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    method(rt, dict, "pop", &[a]);
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    let pair = tuple::from_slice(rt, &[a, i(30)]).expect("pair");
    let pairs = tuple::from_slice(rt, &[pair]).expect("pairs");
    method(rt, dict, "update", &[pairs]);
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    method(rt, dict, "__ior__", &[source]);
    changed(rt, dict, before, &mut versions);
    let before = dict::keys_version(rt, dict);
    method(rt, dict, "__init__", &[source]);
    assert_eq!(
        dict::keys_version(rt, dict),
        before,
        "dict.__init__ merges without clearing"
    );
    let copy = dict::copy(rt, dict).expect("copy");
    let copy = Gc::<Dict>::downcast(copy).expect("copy storage");
    assert_ne!(dict::keys_version(rt, copy), dict::keys_version(rt, dict));
    assert!(versions.insert(dict::keys_version(rt, copy)));
    let tag = rt.new_type_version();
    assert!(
        versions.insert(tag),
        "type and dict versions share the same non-reusing allocator"
    );
    runtime.verify_heap();
}

static HASH: MethodDef = MethodDef::method("cache_hash", NativeFn::NoArgs(cache_hash));
static EQ: MethodDef = MethodDef::method("cache_eq", NativeFn::OneArg(cache_eq));

fn get(rt: &mut Rt, state: Gc<Dict>, key: i64) -> PyResult<Value> {
    Ok(dict::lookup(rt, state, i(key))?.unwrap_or(i(0)))
}

fn increment(rt: &mut Rt, state: Gc<Dict>, key: i64) -> PyResult<()> {
    let count = get(rt, state, key)?.as_int();
    dict::setitem(rt, state, i(key), i(count + 1))
}

fn cache_hash(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("state");
    increment(rt, state, 8)?;
    get(rt, state, 0)
}

fn cache_eq(rt: &mut Rt, state: Value, _other: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("state");
    increment(rt, state, 2)?;
    if get(rt, state, 3)? == Value::TRUE {
        dict::setitem(rt, state, i(3), Value::FALSE)?;
        let target = Gc::<Dict>::downcast(get(rt, state, 4)?).expect("target dict");
        let index = get(rt, state, 5)?.as_int() as u32;
        let version = get(rt, state, 6)?.as_int() as u32;
        let value = get(rt, state, 7)?;
        assert_eq!(dict::keys_version(rt, target), version);
        assert_ne!(version, 0);
        // SAFETY: the fixture saved an index from this dict and verified its nonzero version.
        unsafe { dict::set_value_at(rt, target, index, value) };
    }
    get(rt, state, 1)
}

fn callback_key_class(rt: &mut Rt, state: Gc<Dict>) -> Value {
    let ns = new(rt);
    let state = state.value(rt);
    for (spelling, def) in [("__hash__", &HASH), ("__eq__", &EQ)] {
        let name = string::from_str(rt, spelling).expect("dunder");
        let function = descr::new_native_function(rt, def, state).expect("native callback");
        dict::setitem(rt, ns, name, function).expect("class entry");
    }
    let name = string::from_str(rt, "CacheKey").expect("class name");
    let base = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let ns = ns.value(rt);
    let metaclass = rt.ty(BuiltinType::Type);
    typeops::call_type(rt, metaclass, &[name, bases, ns], Value::NONE).expect("class")
}

#[test]
fn cached_store_preserves_key_version_but_restarts_a_reentrant_equality_probe() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = new(rt);
    let (key, text) = name(rt, "key_replaced_during_eq");
    dict::setitem(rt, dict, key, i(10)).expect("entry");
    let index = dict::str_entry_index(dict, text).expect("index");
    let version = dict::keys_version(rt, dict);
    let state = new(rt);
    let hash = string::hash(rt, text);
    let hash = int::from_i64(rt, hash).expect("hash value");
    dict::setitem(rt, state, i(0), hash).expect("query hash");
    dict::setitem(rt, state, i(1), Value::TRUE).expect("equality result");
    let target = dict.value(rt);
    dict::setitem(rt, state, i(4), target).expect("target");
    dict::setitem(rt, state, i(5), i(i64::from(index))).expect("index");
    dict::setitem(rt, state, i(6), i(i64::from(version))).expect("guard");
    dict::setitem(rt, state, i(7), i(99)).expect("replacement");
    let class = callback_key_class(rt, state);
    let query = call::call(rt, class, &[], Value::NONE).expect("query");
    dict::setitem(rt, state, i(3), Value::TRUE).expect("arm callback");
    assert_eq!(
        dict::lookup(rt, dict, query).expect("reentrant probe"),
        Some(i(99))
    );
    assert_eq!(dict::keys_version(rt, dict), version);
    assert_eq!(get(rt, state, 2).expect("comparison restarted"), i(2));

    // Assigning identical bits during __eq__ must not restart the probe.
    dict::setitem(rt, state, i(2), i(0)).expect("reset comparison count");
    dict::setitem(rt, state, i(7), i(99)).expect("same replacement");
    dict::setitem(rt, state, i(3), Value::TRUE).expect("arm callback");
    assert_eq!(
        dict::lookup(rt, dict, query).expect("identical reentrant write"),
        Some(i(99))
    );
    assert_eq!(dict::keys_version(rt, dict), version);
    assert_eq!(
        get(rt, state, 2).expect("identical write did not restart"),
        i(1)
    );
}

#[test]
fn primitive_lookup_fast_distinguishes_guard_misses_and_never_calls_python() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = new(rt);
    assert_eq!(dict::lookup_fast(rt, dict, i(1)), Some(None));
    let unhashable = list::from_slice(rt, &[]).expect("unsupported key");
    assert_eq!(dict::lookup_fast(rt, dict, unhashable), None);
    dict::setitem(rt, dict, Value::TRUE, i(10)).expect("numeric entry");
    for key in [Value::TRUE, i(1), Value::from_f64(1.0)] {
        assert_eq!(dict::lookup_fast(rt, dict, key), Some(Some(i(10))));
    }
    dict::setitem(rt, dict, Value::from_f64(-0.0), i(20)).expect("zero entry");
    for key in [Value::FALSE, i(0), Value::from_f64(0.0)] {
        assert_eq!(dict::lookup_fast(rt, dict, key), Some(Some(i(20))));
    }
    let (key, _) = name(rt, "fast_string_key");
    dict::setitem(rt, dict, key, i(30)).expect("str entry");
    let equal = string::from_str(rt, "fast_string_key").expect("uncached equal string");
    let allocations = rt.heap().stats().objects_allocated;
    assert_eq!(dict::lookup_fast(rt, dict, equal), Some(Some(i(30))));
    assert_eq!(rt.heap().stats().objects_allocated, allocations);
    for key in 100..500 {
        dict::setitem(rt, dict, i(key), i(key)).expect("resize between probes");
    }
    assert_eq!(dict::lookup_fast(rt, dict, equal), Some(Some(i(30))));
    let bytes = bytes::from_bytes(rt, b"key").expect("unsupported bytes key");
    assert_eq!(dict::lookup_fast(rt, dict, bytes), None);

    let collision = new(rt);
    let state = new(rt);
    dict::setitem(rt, state, i(0), i(0)).expect("constant hash");
    dict::setitem(rt, state, i(1), Value::FALSE).expect("not equal");
    let class = callback_key_class(rt, state);
    let key = call::call(rt, class, &[], Value::NONE).expect("custom key");
    dict::setitem(rt, collision, key, i(40)).expect("custom entry");
    let hashes = get(rt, state, 8).expect("hash count");
    let allocations = rt.heap().stats().objects_allocated;
    assert_eq!(
        dict::lookup_fast(rt, collision, i(0)),
        None,
        "matching custom equality requires fallback"
    );
    assert_eq!(
        dict::lookup_fast(rt, collision, key),
        None,
        "custom hash requires fallback"
    );
    assert_eq!(rt.heap().stats().objects_allocated, allocations);
    assert_eq!(get(rt, state, 8).expect("no hash callbacks"), hashes);
    assert_eq!(get(rt, state, 2).expect("no equality callbacks"), i(0));
    assert_eq!(
        dict::lookup(rt, collision, i(0)).expect("normal fallback"),
        None
    );
    assert_eq!(get(rt, state, 2).expect("fallback invoked equality"), i(1));
    let _ = rt.raise(Exc::ValueError, "preserve pending state");
    assert_eq!(dict::lookup_fast(rt, collision, key), None);
    assert!(rt.pending_matches(Exc::ValueError));
    rt.clear_exception();

    let huge = new(rt);
    let key = int::from_i128(rt, 1_i128 << 60).expect("big int key");
    dict::setitem(rt, huge, key, i(50)).expect("bigint entry");
    assert_eq!(
        dict::lookup_fast(rt, huge, Value::from_f64((1_u64 << 60) as f64)),
        None
    );
    let equal = int::from_i128(rt, 1_i128 << 60).expect("distinct equal big int");
    assert_ne!(key, equal);
    let allocations = rt.heap().stats().objects_allocated;
    for query in [key, equal] {
        assert_eq!(dict::lookup_fast(rt, huge, query), Some(Some(i(50))));
    }
    assert_eq!(rt.heap().stats().objects_allocated, allocations);
    let nan = Value::from_f64(f64::NAN);
    let nan_dict = new(rt);
    dict::setitem(rt, nan_dict, nan, i(60)).expect("NaN entry");
    assert_eq!(
        dict::lookup_fast(rt, nan_dict, nan),
        Some(Some(i(60))),
        "same immediate identity follows normal lookup"
    );
    runtime.verify_heap();
}

#[test]
fn replacing_an_instance_dict_invalidates_old_namespace_cache_guards() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ns = new(rt);
    let class_name = string::from_str(rt, "CachedNamespace").expect("class name");
    let base = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let ns = ns.value(rt);
    let metaclass = rt.ty(BuiltinType::Type);
    let class =
        typeops::call_type(rt, metaclass, &[class_name, bases, ns], Value::NONE).expect("class");
    let object = call::call(rt, class, &[], Value::NONE).expect("object");
    let (key, text) = name(rt, "attribute");
    attribute::setattr(rt, object, key, i(10)).expect("initial instance dict");
    let dict_name = rt.name(Name::Dict);
    let old = attribute::getattr(rt, object, dict_name).expect("old namespace");
    let old_dict = Gc::<Dict>::downcast(old).expect("dict");
    let old_version = dict::keys_version(rt, old_dict);
    assert!(dict::str_entry_index(old_dict, text).is_some());
    let replacement = new(rt);
    dict::setitem(rt, replacement, key, i(20)).expect("replacement entry");
    let before_swap = dict::keys_version(rt, replacement);
    let replacement_value = replacement.value(rt);
    attribute::setattr(rt, object, dict_name, replacement_value).expect("swap namespace");
    assert_ne!(dict::keys_version(rt, replacement), old_version);
    assert_ne!(dict::keys_version(rt, replacement), before_swap);
    assert_eq!(
        attribute::getattr(rt, object, key).expect("reload new namespace"),
        i(20)
    );
    let version = dict::keys_version(rt, replacement);
    attribute::setattr(rt, object, dict_name, replacement_value)
        .expect("same namespace assignment");
    assert_eq!(dict::keys_version(rt, replacement), version);
    attribute::delattr(rt, object, dict_name).expect("delete namespace binding");
    let fresh = attribute::getattr(rt, object, dict_name).expect("lazy replacement namespace");
    let fresh = Gc::<Dict>::downcast(fresh).expect("dict");
    assert_ne!(dict::keys_version(rt, fresh), version);
    assert_ne!(dict::keys_version(rt, fresh), old_version);
    assert_eq!(dict::str_entry_index(fresh, text), None);
    runtime.verify_heap();
}
