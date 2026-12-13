use core::ptr::{NonNull, null_mut};
use std::env;

use abi::{Thread, Value};
use gc::{HeapConfig, Liveness, RootSource, Roots};

use crate::{Exc, Gc, Hooks, PyResult, Rt, RtConfig, call, intern, string};

use super::{
    Dict, FrozenDict, clear, delitem, from_literal_template, keys_version, literal_template, lookup,
    new, setitem, str_entry_index, value_at,
};

struct RuntimeRoots {
    rt: *mut Rt,
}

impl RootSource for RuntimeRoots {
    fn report(&mut self, roots: &mut Roots<'_>) {
        // SAFETY: the boxed runtime stays in place while this root source is installed.
        unsafe { Rt::report_roots(self.rt, roots) };
    }

    fn sweep_weak(&mut self, liveness: &Liveness<'_>) {
        // SAFETY: the source and its boxed runtime outlive the collection.
        unsafe { Rt::sweep_weak(self.rt, liveness) };
    }
}

struct TestRuntime {
    rt: Box<Rt>,
    _shared: Box<crate::runtime::RtShared>,
    roots: Box<RuntimeRoots>,
}

impl TestRuntime {
    fn new() -> Self {
        let config = RtConfig {
            heap: HeapConfig {
                reserve_bytes: 4 << 30,
                stress: env::var_os("X2_GC_STRESS").is_some_and(|value| value == "1"),
                ..HeapConfig::default()
            },
            native_stack_bytes: 1 << 20,
            hash_seed: Some(0),
        };
        let thread = Thread::new(null_mut(), null_mut());
        let mut shared = Box::new(
            crate::runtime::RtShared::new(config, Hooks { call: call_hook }).expect("heap"),
        );
        // SAFETY: the fixture owns the shared runtime and keeps it boxed until Rt drops.
        let rt = unsafe {
            Rt::new(
                thread,
                NonNull::from(&mut *shared),
                config.native_stack_bytes,
            )
        };
        let mut rt = Box::new(rt);
        // SAFETY: the fixture keeps the boxed runtime in place and has no VM context.
        unsafe { Rt::link_thread(&raw mut *rt, null_mut()) };
        let mut roots = Box::new(RuntimeRoots { rt: &raw mut *rt });
        let source: NonNull<dyn RootSource> = NonNull::from(&mut *roots);
        // SAFETY: both boxes stay alive and stable until Drop removes this source.
        unsafe { rt.heap_mut().set_root_source(Some(source)) };
        rt.bootstrap().expect("bootstrap");
        Self {
            rt,
            _shared: shared,
            roots,
        }
    }
}

impl Drop for TestRuntime {
    fn drop(&mut self) {
        // SAFETY: removing a root source is always valid; the source box is still live.
        unsafe { self.rt.heap_mut().set_root_source(None) };
        // Keep the source owned until after it has been detached.
        self.roots.rt = null_mut();
    }
}

fn call_hook(rt: &mut Rt, callable: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if callable.is_func() {
        return Err(rt.raise(
            Exc::SystemError,
            "Python functions cannot run in the objects unit fixture",
        ));
    }
    call::call(rt, callable, args, names)
}

const fn i(value: i64) -> Value {
    Value::int(value).expect("small integer")
}

fn template(rt: &mut Rt, names: &[Value]) -> Gc<FrozenDict> {
    Gc::downcast(literal_template(rt, names.iter().copied()).expect("template")).expect("frozen")
}

fn literal(rt: &mut Rt, template: Gc<FrozenDict>, values: &[Value]) -> Gc<Dict> {
    Gc::exact(from_literal_template(rt, template, values).expect("literal")).expect("exact dict")
}

#[test]
fn materializing_or_widening_with_room_does_not_double_the_bucket_array() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 6, |rt, roots| {
        for (slot, name) in ["one", "two", "three", "four"].into_iter().enumerate() {
            roots.set(slot, intern::intern_static(rt, name).unwrap());
        }
        let owner = template(rt, &roots[..4]);
        roots.set(4, owner.value(rt));
        for compact in [false, true] {
            let map = if compact {
                literal(rt, owner, &[i(0), i(1), i(2), i(3)])
            } else {
                let m = Gc::<Dict>::exact(new(rt).unwrap()).unwrap();
                roots.set(5, m.value(rt));
                for n in 0..4 { setitem(rt, m, roots[n], i(n as i64)).unwrap(); }
                m
            };
            roots.set(5, map.value(rt));
            let before = map.slots();
            setitem(rt, map, i(4), i(44)).unwrap();
            assert_eq!(map.slots(), before);
            assert_eq!(lookup(rt, map, roots[3]).unwrap(), Some(i(3)));
            assert_eq!(lookup(rt, map, i(4)).unwrap(), Some(i(44)));
            // The next insertion really does exhaust this table.
            setitem(rt, map, i(5), i(55)).unwrap();
            assert!(map.slots() > before);
        }
    });
}

#[test]
fn repeated_plain_layouts_share_string_positions_not_watch_masks_or_values() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 5, |rt, roots| {
        let other = intern::intern_static(rt, "second_name").unwrap();
        roots.set(0, other);
        // Equal spellings need not be the same key object. The witness roots its
        // own strings even after the first sampled dictionary stops being live.
        for i in 0..3 {
            let map = Gc::<Dict>::exact(new(rt).unwrap()).unwrap();
            roots.set(i + 1, map.value(rt));
            let key = string::from_latin1(rt, b"first_name").unwrap();
            roots.set(4, key);
            setitem(rt, map, key, Value::TRUE).unwrap();
            setitem(rt, map, other, Value::int(i as i64).unwrap()).unwrap();
            assert!(super::learn_plain_table(rt, map));
        }
        let second = Gc::<Dict>::exact(roots[2]).unwrap();
        let third = Gc::<Dict>::exact(roots[3]).unwrap();
        let layout = super::plain_layout(second);
        assert_ne!(layout, 0);
        assert_eq!(super::plain_layout(third), layout);
        assert_eq!(super::watchers(second), 0);
        super::set_watchers(rt, second, 0);
        assert_eq!(super::plain_layout(second), layout);
        super::set_watchers(rt, second, 4);
        assert_eq!(super::watchers(second), 4);
        assert_eq!(super::plain_layout(second), 0);
        super::set_watchers(rt, second, 0);
        assert!(super::learn_plain_table(rt, second));
        assert_eq!(super::plain_layout(second), layout);
        assert_eq!(super::lookup_fast(rt, second, other), Some(Some(i(1))));
        assert_eq!(super::lookup_fast(rt, third, other), Some(Some(i(2))));
        delitem(rt, third, other).unwrap();
        assert_eq!(super::plain_layout(third), 0);
        assert_eq!(super::lookup_fast(rt, third, other), Some(None));
    });
}

#[test]
fn materialized_prediction_checks_actual_key_and_rejects_general_tables() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 3, |rt, roots| {
        let key = intern::intern_static(rt, "member").unwrap();
        roots.set(0, key);
        let other = intern::intern_static(rt, "other").unwrap();
        roots.set(1, other);
        roots.set(2, new(rt).unwrap());
        let map = Gc::<Dict>::exact(roots[2]).unwrap();
        setitem(rt, map, key, i(12)).unwrap();
        assert!(super::learn_plain_table(rt, map));
        assert_eq!(map.shape.get(), 0);
        assert_eq!(map.shape.strings(), 0);
        assert_eq!(super::plain_entry(map, 0, key), Some(i(12)));
        assert_eq!(super::plain_entry(map, 0, other), None);
        assert_eq!(super::plain_entry(map, 1, key), None);
        setitem(rt, map, other, i(1)).unwrap();
        assert!(!map.shape.plain_table());
        delitem(rt, map, key).unwrap();
        assert!(super::learn_plain_table(rt, map));
        assert_eq!(super::plain_entry(map, 0, key), None);
        setitem(rt, map, i(0), i(3)).unwrap();
        assert!(!super::learn_plain_table(rt, map));
    });
}

#[test]
fn literal_shapes_share_offsets_not_identity_and_drop_on_key_changes() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let x = intern::intern_static(rt, "point_x").unwrap();
    let y = intern::intern_static(rt, "point_y").unwrap();
    let one = template(rt, &[x, y]);
    let two = template(rt, &[x, y]);
    let reverse = template(rt, &[y, x]);
    let a = literal(rt, one, &[i(0), i(1)]);
    let b = literal(rt, two, &[i(2), i(3)]);
    let c = literal(rt, reverse, &[i(4), i(5)]);
    let shape = a.shape.get();
    assert_ne!(shape, 0);
    assert_ne!(c.shape.get(), shape);
    assert_eq!(b.shape.get(), shape);
    assert_ne!(keys_version(rt, a), keys_version(rt, b));

    let x_index = str_entry_index(a, Gc::exact(x).unwrap()).unwrap();
    assert_eq!(x_index, 0);
    setitem(rt, b, x, i(6)).unwrap();
    assert_eq!(b.shape.get(), shape);
    // SAFETY: a and b both have the same nonzero shape as when x_index was looked up.
    unsafe {
        assert_eq!(value_at(a, x_index), i(0));
        assert_eq!(value_at(b, x_index), i(6));
    }
    delitem(rt, a, x).unwrap();
    setitem(rt, a, x, i(7)).unwrap();
    assert_eq!(a.shape.get(), 0);
    assert_ne!(str_entry_index(a, Gc::exact(x).unwrap()).unwrap(), x_index);
    assert_eq!(lookup(rt, c, x).unwrap(), Some(i(5)));
    assert_eq!(b.shape.get(), shape);
    assert_eq!(lookup(rt, FrozenDict::table(one), x).unwrap(), Some(Value::NONE));

    assert!(super::move_ordered_key(rt, c, x, false).unwrap());
    assert_eq!(c.shape.get(), 0);
    clear(rt, b);
    assert_eq!(b.shape.get(), 0);
    assert_eq!(literal(rt, one, &[i(8), i(9)]).shape.get(), shape);
}

#[test]
fn symbol_suffix_preserves_only_string_slots_across_copy_gc_and_spill() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 4, |rt, roots| {
        let x = intern::intern_static(rt, "prefix").unwrap();
        roots.set(0, x);
        let layout = template(rt, &[x]);
        roots.set(1, layout.value(rt));
        let map = literal(rt, layout, &[i(1)]);
        roots.set(2, map.value(rt));
        let shape = map.shape.get();
        let before = keys_version(rt, map);
        // Static types provide the same disjoint identity-key protocol as VM symbols.
        let identity_type = rt.ty(crate::BuiltinType::Type);
        super::register_js_symbol_type(rt, identity_type);
        let a = rt.ty(crate::BuiltinType::Dict).value(rt);
        let b = rt.ty(crate::BuiltinType::Tuple).value(rt);
        setitem(rt, map, a, i(2)).unwrap();
        assert_ne!(before, keys_version(rt, map));
        assert_ne!(shape, 0);
        assert_eq!(map.shape.strings(), shape);
        assert_eq!(map.shape.get(), 0, "no proof of arity, template or symbol identity");
        let young = new(rt).unwrap();
        setitem(rt, map, x, young).unwrap();
        setitem(rt, map, b, i(3)).unwrap();
        delitem(rt, map, a).unwrap();
        setitem(rt, map, a, i(4)).unwrap();
        rt.collect();
        assert_eq!(map.shape.strings(), shape);
        let copy = Gc::<Dict>::exact(super::copy(rt, map).unwrap()).unwrap();
        roots.set(3, copy.value(rt));
        for m in [map, copy] {
            let mut cursor = 0;
            assert_eq!(super::next_item(m, &mut cursor), Some((x, young)));
            assert_eq!(super::next_item(m, &mut cursor), Some((b, i(3))));
            assert_eq!(super::next_item(m, &mut cursor), Some((a, i(4))));
            assert_eq!(super::next_item(m, &mut cursor), None);
        }
        // A Python structural write must spill the current value, not its initial copy.
        setitem(rt, map, i(7), i(8)).unwrap();
        assert_eq!(map.shape.strings(), 0);
        assert_eq!(lookup(rt, map, x).unwrap(), Some(young));
        assert_eq!(lookup(rt, map, a).unwrap(), Some(i(4)));
    });
}

#[test]
fn literals_share_read_only_buckets_through_colliding_deletions() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    // Nine distinct names must include a collision in the eight-slot literal table.
    let mut by_bucket = [None; 8];
    let (first, second) = crate::Name::ALL[..9]
        .iter()
        .find_map(|&name| {
            let key = rt.name(name);
            let slot = string::hash(rt, Gc::exact(key).unwrap()) as usize & 7;
            by_bucket[slot].replace(key).map(|old| (old, key))
        })
        .unwrap();
    let template = template(rt, &[first, second]);
    let a = literal(rt, template, &[i(1), i(2)]);
    let b = literal(rt, template, &[i(3), i(4)]);
    assert_eq!(a.indices(), FrozenDict::table(template).indices());
    assert_eq!(a.indices(), b.indices());
    assert_ne!(a.entries(), b.entries());
    assert_ne!(a.key_table().mode.get() & super::MODE_COLLISIONS, 0);
    delitem(rt, a, first).unwrap();
    assert_ne!(a.indices(), b.indices());
    assert_eq!(lookup(rt, a, second).unwrap(), Some(i(2)));
    assert_eq!(lookup(rt, b, first).unwrap(), Some(i(3)));
    setitem(rt, a, first, i(5)).unwrap();
    assert_eq!(lookup(rt, a, second).unwrap(), Some(i(2)));
    assert_eq!(lookup(rt, b, second).unwrap(), Some(i(4)));
    rt.collect();
    rt.heap().verify().expect("literal buffers and entries traced");
}

#[test]
fn literal_shapes_do_not_bypass_watchers_or_lazy_values() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let key = rt.name(crate::Name::New);
    let template = template(rt, &[key]);
    let watched = literal(rt, template, &[Value::NONE]);
    super::set_watchers(rt, watched, 1);
    assert_eq!(watched.shape.get(), 0);
    assert_eq!(keys_version(rt, watched), 0);
    super::set_watchers(rt, watched, 0);
    assert_eq!(watched.shape.get(), 0);

    let ty = crate::typeops::new_static_type(
        rt,
        &crate::typeops::StaticTypeSpec {
            name: "lazy_import",
            module: "test",
            doc: None,
            layout: crate::instance::layout(0),
            flags: crate::TypeFlags::BASE_TYPE,
            methods: &[],
        },
        &[],
    )
    .unwrap();
    rt.set_lazy_import_type(ty);
    let lazy = crate::instance::new(rt, ty).unwrap();
    let initial = literal(rt, template, &[lazy]);
    assert_eq!(initial.shape.get(), 0);
    assert_eq!(keys_version(rt, initial), 0);
    let changed = literal(rt, template, &[i(1)]);
    assert_ne!(changed.shape.get(), 0);
    setitem(rt, changed, key, lazy).unwrap();
    assert_eq!(changed.shape.get(), 0);
    assert_eq!(keys_version(rt, changed), 0);

    // Spare capacity enables transitions, but overwriting by an equal string must
    // keep the original key and layout. A later lazy value must still invalidate it.
    let empty = super::literal_template(rt, [].into_iter()).unwrap();
    let growable = literal(rt, Gc::downcast(empty).unwrap(), &[]);
    super::set_js_property(rt, growable, key, i(1)).unwrap();
    let shape = growable.shape.get();
    assert_ne!(shape, 0);
    let equal = string::from_str(rt, "__new__").unwrap();
    super::set_js_property(rt, growable, equal, i(2)).unwrap();
    assert_eq!(growable.shape.get(), shape);
    assert_eq!(super::next_item(growable, &mut 0), Some((key, i(2))));
    super::set_js_property(rt, growable, equal, lazy).unwrap();
    assert_eq!(growable.shape.get(), 0);
    assert_eq!(keys_version(rt, growable), 0);

    // A receiver sharing its layout's descriptors takes a lazy import only after leaving
    // the layout, by every store path: readers find it by its mode and owner alone.
    for raw in [false, true] {
        let shared = literal(rt, template, &[i(3)]);
        assert!(super::define_accessor(rt, shared, key, i(11), i(4)).unwrap());
        assert!(super::shared_layout_owner(shared).is_some());
        assert!(!super::define_accessor(rt, shared, key, i(11), lazy).unwrap());
        if raw {
            // The leaf stores decline a shared layout's receiver whatever the value: a store
            // over an accessor entry or of a lazy import first gives it its own table.
            // SAFETY: an immediate value needs no barrier.
            assert!(!unsafe { super::store_first_unwatched(shared, key, i(5)) });
            assert!(super::shared_layout_owner(shared).is_some());
            assert!(!super::store_first(rt, shared, key, lazy));
            rt.barrier(shared);
            // SAFETY: the full barrier just remembered the owner; no safepoint since.
            assert!(!unsafe { super::store_first_unwatched(shared, key, lazy) });
            assert!(super::shared_layout_owner(shared).is_some());
        }
        setitem(rt, shared, key, lazy).unwrap();
        assert!(super::shared_layout_owner(shared).is_none() && !super::metadata_shared(shared));
        assert_eq!(lookup(rt, shared, key).unwrap(), Some(lazy));
        let described = lookup(rt, super::metadata(shared).unwrap(), key).unwrap().and_then(Gc::<crate::tuple::Tuple>::exact).expect("descriptor");
        assert_eq!(crate::tuple::item(described, 0), i(11));
    }

    let leaf = literal(rt, template, &[i(2)]);
    rt.barrier(leaf);
    // SAFETY: the owner is live, and the preceding full barrier remembered its new edges.
    assert!(!unsafe { gc::Heap::needs_barrier(leaf.header_ptr()) });
    // SAFETY: no collection or safepoint since the successful barrier test.
    assert!(unsafe { super::store_first_unwatched(leaf, key, lazy) });
    assert_eq!(leaf.shape.get(), 0);
    assert_eq!(keys_version(rt, leaf), 0);
}

#[test]
fn compact_aliases_transition_without_changing_copies_or_shared_keys() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let [x, y] = [crate::Name::Init, crate::Name::Del].map(|n| rt.name(n));
    let template = template(rt, &[x, y]);
    let table = FrozenDict::table(template);
    assert_eq!(table.shape.get(), 0);
    let before = rt.heap().stats();
    let a = Gc::<Dict>::exact(super::blank_literal(rt, template).unwrap()).unwrap();
    let after = rt.heap().stats();
    assert_eq!(after.objects_allocated - before.objects_allocated, 1);
    assert_eq!(after.bytes_allocated - before.bytes_allocated, 48);
    assert_eq!(rt.heap().allocated_size(a.header_ptr()), Some(48));
    assert_eq!(crate::typeops::allocation_size(rt, a.value(rt)), 48);
    let b = literal(rt, template, &[i(3), i(4)]);
    let version = keys_version(rt, a);
    let peer_version = keys_version(rt, b);
    let (index, word, blank) = super::str_entry_slot(rt, a, Gc::exact(y).unwrap()).unwrap();
    assert_eq!((index, word, blank), (1, 1, Value::NONE));
    assert_eq!(
        a.entries().addr() - a.as_ptr().addr(),
        Dict::INLINE_VALUES_OFFSET
    );
    assert!(super::identity_probe_layout(a, y).is_none());
    // SAFETY: `index` is live and `version` still matches this exact dictionary.
    let alias = unsafe { super::value_slot(a, index) };
    rt.collect();
    let young = string::from_str(rt, "young compact slot").unwrap();
    setitem(rt, a, y, young).unwrap();
    assert_eq!(a.keys_version.get(), version);
    // SAFETY: only the value changed, so the old address still denotes the same entry.
    assert_eq!(unsafe { alias.read() }, young);
    rt.heap().verify().expect("inline barrier");
    rt.heap_mut().collect_young();
    let copy = Gc::<Dict>::exact(super::copy(rt, a).unwrap()).unwrap();
    let frozen = super::frozen_from_dict(rt, a).unwrap();
    let size = crate::typeops::allocation_size(rt, a.value(rt));
    setitem(rt, a, i(1), i(5)).unwrap(); // materialize directly into general entries
    assert!(!a.inline());
    assert!(!a.has_embedded_table());
    assert!(super::identity_probe_layout(a, y).is_none());
    assert_eq!(a.shape.get(), 0);
    assert_ne!(keys_version(rt, a), version);
    assert_eq!(b.keys_version.get(), peer_version);
    assert_eq!(lookup(rt, b, y).unwrap(), Some(i(4)));
    assert_eq!(lookup(rt, copy, y).unwrap(), Some(young));
    assert_eq!(lookup(rt, super::frozen_storage(frozen).unwrap(), y).unwrap(), Some(young));
    assert_eq!(lookup(rt, table, y).unwrap(), Some(Value::NONE));
    assert!(setitem(rt, table, y, i(1)).is_err());
    rt.clear_exception();
    assert!(delitem(rt, table, y).is_err());
    rt.clear_exception();
    clear(rt, a);
    assert_eq!(crate::typeops::allocation_size(rt, a.value(rt)), size);
    clear(rt, b); // drop owner and inline value edges without allocating a table
    assert!(!b.has_embedded_table());
    assert!(!b.inline());
    assert_ne!(keys_version(rt, b), peer_version);
    assert!(b.entries().is_null());
    // Repopulating a cleared compact receiver doesn't reinstall a shape or move it.
    setitem(rt, b, y, i(9)).unwrap();
    assert_eq!(lookup(rt, b, y).unwrap(), Some(i(9)));
    assert_eq!(b.shape.get(), 0);
    assert_eq!(rt.heap().allocated_size(b.header_ptr()), Some(48));
    rt.collect();
    rt.heap().verify().expect("materialized, copied and cleared owners");
}

#[test]
fn literal_rejects_ambiguous_names_and_non_dense_external_templates() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let [x, y, z] = [crate::Name::New, crate::Name::Init, crate::Name::Del].map(|n| rt.name(n));
    assert!(literal_template(rt, [x, x].into_iter()).is_err());
    rt.clear_exception();
    let dense = template(rt, &[x]);
    assert!(from_literal_template(rt, dense, &[]).is_err());
    rt.clear_exception();

    let source = Gc::<Dict>::exact(new(rt).unwrap()).unwrap();
    for key in [x, y, z] {
        setitem(rt, source, key, Value::NONE).unwrap();
    }
    delitem(rt, source, y).unwrap();
    let with_hole = Gc::downcast(super::frozen_from_dict(rt, source).unwrap()).unwrap();
    assert!(from_literal_template(rt, with_hole, &[i(1), i(2)]).is_err());
    rt.clear_exception();
    clear(rt, source);
    setitem(rt, source, i(1), Value::TRUE).unwrap();
    let general = Gc::downcast(super::frozen_from_dict(rt, source).unwrap()).unwrap();
    assert!(from_literal_template(rt, general, &[i(2)]).is_err());
}

#[test]
fn incremental_js_shapes_reuse_transitions_and_literal_offsets() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let [x, y] = [crate::Name::New, crate::Name::Init].map(|n| rt.name(n));
    let empty = template(rt, &[]);
    let a = literal(rt, empty, &[]);
    let b = literal(rt, empty, &[]);
    let xy = template(rt, &[x, y]);
    let fixed = literal(rt, xy, &[i(10), i(11)]);
    let root_shape = a.shape.get();
    let root_version = keys_version(rt, a);
    assert_ne!(root_shape, 0);
    assert!(super::lookup_js_transition(rt, a, x).is_none());

    super::set_js_property(rt, a, x, i(1)).unwrap();
    let x_shape = a.shape.get();
    let first = super::lookup_js_transition(rt, b, x).unwrap();
    assert_ne!(x_shape, root_shape);
    assert_ne!(keys_version(rt, a), root_version);
    assert!(super::apply_transition(rt, b, first, i(2)));
    assert_eq!(b.shape.get(), x_shape);
    let x_version = keys_version(rt, b);
    assert!(!super::apply_transition(rt, b, first, Value::NONE));

    assert_eq!(lookup(rt, a, y).unwrap(), None);
    super::set_js_property(rt, a, y, i(3)).unwrap();
    assert_eq!(lookup(rt, a, y).unwrap(), Some(i(3)));
    assert_eq!(lookup(rt, b, y).unwrap(), None);
    assert_eq!(lookup(rt, fixed, y).unwrap(), Some(i(11)));
    let second = super::lookup_js_transition(rt, b, y).unwrap();
    rt.collect();
    let young = string::from_str(rt, "young transition value").unwrap();
    assert!(super::apply_transition(rt, b, second, young));
    rt.heap().verify().unwrap();
    rt.heap_mut().collect_young();
    assert_eq!(lookup(rt, b, y).unwrap(), Some(young));
    assert_ne!(keys_version(rt, b), x_version);
    assert_eq!(b.shape.get(), fixed.shape.get());
    assert_eq!(a.shape.get(), fixed.shape.get());
    let y = Gc::exact(y).unwrap();
    assert_eq!(super::str_entry_slot(rt, a, y).unwrap().1, 1);
    assert_eq!(super::str_entry_slot(rt, fixed, y).unwrap().1, 1);

    // Same layout ID, but insufficient capacity: a transition recorded on a dynamic
    // receiver must not write past an exact-size static allocation.
    let one = template(rt, &[x]);
    let full = literal(rt, one, &[Value::TRUE]);
    assert_eq!(full.shape.get(), x_shape);
    assert!(!super::apply_transition(rt, full, second, Value::FALSE));
    assert_eq!(super::len(full), 1);

    // The first full receiver grows a private compact value buffer; later
    // allocations at this template take the same edge in their reserved tail.
    super::set_js_property(rt, full, y.value(rt), Value::TRUE).unwrap();
    assert_eq!(full.shape.get(), fixed.shape.get() | super::DictShape::EXTERNAL_VALUES);
    assert_eq!(lookup(rt, full, y.value(rt)).unwrap(), Some(Value::TRUE));
    let grown = literal(rt, one, &[i(13)]);
    assert!(super::apply_transition(rt, grown, second, i(14)));
    assert_eq!(lookup(rt, grown, y.value(rt)).unwrap(), Some(i(14)));

    let python = literal(rt, empty, &[]);
    setitem(rt, python, x, i(4)).unwrap();
    assert_eq!(python.shape.get(), x_shape);
    let second_key = y.value(rt);
    setitem(rt, python, second_key, i(6)).unwrap();
    assert_eq!(python.shape.get(), fixed.shape.get());

    // An equal Python key that is NOT the canonical object must not take a JS
    // name transition. Ordinary insertion keeps and exposes the actual object.
    let dynamic = literal(rt, empty, &[]);
    let equal_x = string::from_str(rt, "__new__").unwrap();
    assert_ne!(equal_x, x);
    assert!(super::lookup_transition(rt, dynamic, equal_x).is_none());
    setitem(rt, dynamic, equal_x, i(8)).unwrap();
    assert!(!dynamic.inline());
    assert_eq!(super::next_item(dynamic, &mut 0), Some((equal_x, i(8))));
    assert!(!string::is_interned(Gc::exact(equal_x).unwrap()));
    // The equivalent traced JS assignment may substitute the canonical property
    // name and keep precisely the same compact layout as the interpreter.
    let js = literal(rt, empty, &[]);
    super::set_js_fast(rt, js, equal_x, i(9)).unwrap().unwrap();
    assert_eq!(js.shape.get(), x_shape);
    assert_eq!(super::next_item(js, &mut 0), Some((x, i(9))));
    let watched = literal(rt, empty, &[]);
    super::set_watchers(rt, watched, 1);
    assert!(!super::apply_transition(rt, watched, first, Value::TRUE));
    super::set_js_property(rt, watched, x, i(5)).unwrap();
    assert_eq!(watched.shape.get(), 0);
    assert_eq!(keys_version(rt, watched), 0);

    // The capacity bound affects one receiver, not the transition graph or its peers.
    let many = literal(rt, empty, &[]);
    for (i, &name) in crate::Name::ALL[..=super::MAX_JS_SHAPE_KEYS].iter().enumerate() {
        let key = rt.name(name);
        super::set_js_property(rt, many, key, Value::TRUE).unwrap();
        assert_eq!(many.inline(), i < super::MAX_JS_SHAPE_KEYS);
    }
    assert_eq!(super::len(many), super::MAX_JS_SHAPE_KEYS + 1);
    assert_eq!(fixed.shape.get(), b.shape.get());
    let untouched = literal(rt, empty, &[]);
    assert_eq!(untouched.shape.get(), root_shape);
    clear(rt, untouched);
    assert_eq!(untouched.shape.get(), 0);
}

#[test]
fn compact_subtype_field_stays_after_capacity_across_detach_and_clear() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let base = rt.ty(crate::BuiltinType::Dict);
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = crate::typeops::new_static_type(
        rt,
        &crate::typeops::StaticTypeSpec {
            name: "DictWithPrototype",
            module: "test",
            doc: None,
            layout,
            flags: crate::TypeFlags::BASE_TYPE,
            methods: &[],
        },
        &[base],
    ).unwrap();
    let dict = super::new_dynamic_with_type(rt, ty).unwrap();
    let object = dict.value(rt);
    let content = Dict::INLINE_VALUES_OFFSET + dict.header().aux() as usize * size_of::<Value>();
    let field = rt.fields(object).unwrap();
    assert_eq!(field.len(), 1);
    assert_eq!(crate::typeops::allocation_size(rt, object), content + size_of::<Value>());
    rt.collect();
    let proto = new(rt).unwrap();
    field.set(rt, 0, proto);
    let key = rt.name(crate::Name::Init);
    super::set_js_property(rt, dict, key, i(1)).unwrap();
    assert_ne!(dict.shape.get(), 0);
    let version = keys_version(rt, dict);
    super::watch_keys_for_jit(dict);
    // A JIT-dependent receiver cannot take the inline add-property transition.
    let value = string::from_str(rt, "detached value").unwrap();
    let key2 = rt.name(crate::Name::Del);
    super::set_js_property(rt, dict, key2, value).unwrap();
    assert!(!dict.has_embedded_table());
    assert_eq!(dict.shape.get(), 0);
    assert_ne!(keys_version(rt, dict), version);
    rt.heap().verify().unwrap();
    rt.heap_mut().collect_young();
    assert_eq!(lookup(rt, dict, key2).unwrap(), Some(value));
    assert_eq!(rt.fields(object).unwrap().get(0), proto);
    let before = rt.heap().stats().objects_allocated;
    clear(rt, dict);
    assert_eq!(rt.heap().stats().objects_allocated, before);
    assert_eq!(super::len(dict), 0);
    assert_eq!(crate::typeops::allocation_size(rt, object), content + size_of::<Value>());
    assert_eq!(rt.fields(object).unwrap().get(0), proto);
    setitem(rt, dict, i(2), value).unwrap();
    rt.collect();
    assert_eq!(lookup(rt, dict, i(2)).unwrap(), Some(value));
    assert_eq!(rt.fields(object).unwrap().get(0), proto);
    rt.heap().verify().unwrap();
}

#[test]
fn oversized_literals_and_unprepared_frozen_keys_use_ordinary_storage() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let mut names = [Value::NONE; 256];
    for (index, value) in names.iter_mut().enumerate() {
        *value = string::from_str(rt, &index.to_string()).unwrap();
    }
    let wide = template(rt, &names);
    assert!(super::prepared_literal_plan(wide).is_none());
    let ordinary = literal(rt, wide, &names);
    assert_eq!(ordinary.shape.get(), 0);
    assert!(!ordinary.inline());
    assert_eq!(lookup(rt, ordinary, names[255]).unwrap(), Some(names[255]));
    let only = Gc::<Dict>::exact(new(rt).unwrap()).unwrap();
    setitem(rt, only, names[0], i(9)).unwrap();
    let external = Gc::downcast(super::frozen_from_dict(rt, only).unwrap()).unwrap();
    assert!(super::prepared_literal_plan(external).is_none());
    let result = literal(rt, external, &[i(8)]);
    assert!(!result.inline());
    assert_eq!(lookup(rt, result, names[0]).unwrap(), Some(i(8)));
}

#[test]
fn heap_integer_keys_keep_identity_and_cross_numeric_equality() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 5, |rt, roots| {
        roots.set(0, new(rt).unwrap());
        let dict = Gc::<Dict>::exact(roots[0]).unwrap();
        let n = 1_i128 << 60;
        let first = crate::int::from_i128(rt, n).unwrap();
        roots.set(1, first);
        let equal = crate::int::from_i128(rt, n).unwrap();
        roots.set(2, equal);
        let collision = crate::int::from_i128(rt, n + i128::from(crate::hashing::MODULUS)).unwrap();
        roots.set(3, collision);
        assert_ne!(first, equal);
        setitem(rt, dict, first, i(1)).unwrap();
        setitem(rt, dict, collision, i(2)).unwrap();
        assert_eq!(super::identity_probe_layout(dict, first).unwrap().2, Some(i(1)));
        assert!(super::identity_probe_layout(dict, equal).is_none());
        let min = crate::int::from_i64(rt, i64::MIN).unwrap();
        assert!(super::identity_probe_layout(dict, min).is_none());
        setitem(rt, dict, equal, i(3)).unwrap();
        let float = Value::from_f64(n as f64);
        assert_eq!(lookup(rt, dict, float).unwrap(), Some(i(3)));
        assert_eq!(super::pop_ordered_end(rt, dict, false).unwrap(), Some((first, i(3))));
        assert_eq!(lookup(rt, dict, collision).unwrap(), Some(i(2)));
        setitem(rt, dict, float, i(4)).unwrap();
        assert_eq!(super::remove(rt, dict, equal).unwrap(), Some(i(4)));

        let set = crate::set::new(rt).unwrap();
        roots.set(4, set);
        crate::set::add_any(rt, set, first).unwrap();
        crate::set::add_any(rt, set, collision).unwrap();
        crate::set::add_any(rt, set, equal).unwrap();
        assert_eq!(crate::set::len_any(set), Some(2));
        assert!(crate::set::contains_any(rt, set, float).unwrap());
    });
}

#[test]
fn colliding_integer_subclass_equality_is_not_bypassed() {
    use crate::{BuiltinType, MethodDef, NativeFn, int, typeops};

    static METHODS: &[MethodDef] = &[
        MethodDef::method("__eq__", NativeFn::OneArg(|rt, _, _| {
            Err(rt.raise(Exc::ValueError, "comparison ran"))
        })),
        MethodDef::method("__hash__", NativeFn::NoArgs(int::to_exact)),
    ];
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 5, |rt, roots| {
        let base = rt.ty(BuiltinType::Int);
        let class = typeops::new_static_type(rt, &typeops::StaticTypeSpec {
            name: "CollidingInt",
            module: "test",
            layout: base.layout(),
            flags: crate::TypeFlags::NONE,
            doc: None,
            methods: METHODS,
        }, &[base]).unwrap();
        roots.set(0, class.value(rt));
        let key = int::from_i64(rt, 1_i64 << 60).unwrap();
        roots.set(1, key);
        let sub = int::subclass(rt, class, key).unwrap();
        roots.set(2, sub);
        roots.set(3, new(rt).unwrap());
        let dict = Gc::<Dict>::exact(roots[3]).unwrap();
        setitem(rt, dict, sub, i(1)).unwrap();
        assert!(lookup(rt, dict, key).is_err() && rt.catch(Exc::ValueError));
        clear(rt, dict);
        setitem(rt, dict, key, i(2)).unwrap();
        assert!(super::remove(rt, dict, sub).is_err() && rt.catch(Exc::ValueError));
        assert_eq!(lookup(rt, dict, key).unwrap(), Some(i(2)));

        let set = crate::set::new(rt).unwrap();
        roots.set(4, set);
        crate::set::add_any(rt, set, sub).unwrap();
        assert!(crate::set::contains_any(rt, set, key).is_err() && rt.catch(Exc::ValueError));
    });
}

#[test]
fn ordered_moves_remember_young_values_at_their_new_entry() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let dict = Gc::<Dict>::downcast(new(rt).expect("dict")).expect("dict");
    for key in 0..320 {
        setitem(rt, dict, i(key), i(key)).expect("insert");
    }
    rt.collect();
    let buffer = dict.entries();
    let young = string::from_str(rt, "young tail").expect("string");
    setitem(rt, dict, i(0), young).expect("replace first value");
    assert!(super::move_ordered_key(rt, dict, i(0), true).expect("move to tail"));
    assert_eq!(dict.entries(), buffer, "move used the spare tail entry");
    rt.heap()
        .verify()
        .expect("destination card remembers the young value");
    rt.heap_mut().collect_young();

    let young = string::from_str(rt, "young head").expect("string");
    setitem(rt, dict, i(0), young).expect("replace tail value");
    assert!(super::move_ordered_key(rt, dict, i(0), false).expect("move to head"));
    assert_eq!(dict.entries(), buffer, "move reused the leading hole");
    rt.heap()
        .verify()
        .expect("front destination card remembers the young value");
    rt.heap_mut().collect_young();
    assert_eq!(super::lookup(rt, dict, i(0)).expect("lookup"), Some(young));
}

#[test]
fn key_versions_come_from_the_counter_only_when_a_cache_asks() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let key = intern::intern_static(rt, "lazy_key").expect("interned key");
    let churn = Gc::<Dict>::downcast(new(rt).expect("dict")).expect("dict");
    let before = rt.shared.get().next_type_version;
    for round in 0..1000 {
        setitem(rt, churn, i(round), i(round)).expect("insert");
        delitem(rt, churn, i(round)).expect("delete");
    }
    setitem(rt, churn, key, i(1)).expect("insert");
    assert_eq!(
        rt.shared.get().next_type_version,
        before,
        "uncached key changes use no versions"
    );
    assert_eq!(churn.keys_version.get(), 0);
    let version = keys_version(rt, churn);
    assert_ne!(version, 0);
    assert_eq!(
        keys_version(rt, churn),
        version,
        "an unchanged dict keeps its version"
    );
    assert_eq!(rt.shared.get().next_type_version, before + 1);
}

#[test]
fn failed_string_table_growth_leaves_existing_entries_writable() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 3, |rt, roots| {
        roots.set(0, new(rt).unwrap());
        roots.set(1, intern::intern_static(rt, "before_growth").unwrap());
        roots.set(2, intern::intern_static(rt, "after_growth").unwrap());
        let map = Gc::<Dict>::exact(roots[0]).unwrap();
        super::set_fast(rt, map, roots[1], i(1)).unwrap().unwrap();
        // Drive the same buffer allocation as a full-table string insert, with a
        // deterministically unrepresentable capacity rather than exhausting RAM.
        let slots = 1usize << (usize::BITS - 1);
        assert!(super::rebuild(rt, map, slots, super::EntryKind::Strings).is_err());
        assert!(rt.catch(Exc::MemoryError));
        assert_eq!(super::lookup_fast(rt, map, roots[1]), Some(Some(i(1))));
        assert_eq!(super::lookup_fast(rt, map, roots[2]), Some(None));
        super::set_fast(rt, map, roots[2], i(2)).unwrap().unwrap();
        let mut cursor = 0;
        assert_eq!(super::next_item(map, &mut cursor), Some((roots[1], i(1))));
        assert_eq!(super::next_item(map, &mut cursor), Some((roots[2], i(2))));
        assert_eq!(super::next_item(map, &mut cursor), None);
    });
}

#[test]
fn exhausted_key_version_counter_never_reuses_tags_or_issues_cache_poison() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let key = intern::intern_static(rt, "exhaustion_key").expect("interned key");
    let extra = intern::intern_static(rt, "extra_key").expect("interned key");
    let text = Gc::<string::Str>::downcast(key).expect("str");
    let stable = Gc::<Dict>::downcast(new(rt).expect("dict")).expect("dict");
    setitem(rt, stable, key, i(1)).expect("initial key");
    let stable_version = keys_version(rt, stable);
    assert_ne!(stable_version, 0);
    let index = str_entry_index(stable, text).expect("index");
    rt.shared.get_mut().next_type_version = u32::MAX - 1;
    setitem(rt, stable, key, i(2)).expect("value-only update");
    assert_eq!(stable.keys_version.get(), stable_version);
    assert_eq!(rt.shared.get().next_type_version, u32::MAX - 1);
    // SAFETY: only the value changed; the original nonzero key version still matches.
    assert_eq!(unsafe { value_at(stable, index) }, i(2));

    // Fresh dicts and key changes take no version until a cache asks, at the boundary too.
    let last = Gc::<Dict>::downcast(new(rt).expect("last cacheable dict")).expect("dict");
    let exhausted = Gc::<Dict>::downcast(new(rt).expect("uncacheable dict")).expect("dict");
    setitem(rt, last, key, i(3)).expect("structural change before asking");
    assert_eq!(rt.shared.get().next_type_version, u32::MAX - 1);
    assert_eq!(keys_version(rt, last), u32::MAX - 1);
    assert_ne!(keys_version(rt, last), stable_version);
    assert_eq!(keys_version(rt, exhausted), 0, "the counter is exhausted");
    assert_eq!(rt.new_type_version(), 0);
    setitem(rt, last, extra, i(3)).expect("structural mutation drops the last tag");
    assert_eq!(keys_version(rt, last), 0);
    setitem(rt, stable, extra, i(4)).expect("previously cacheable dict invalidated");
    assert_eq!(keys_version(rt, stable), 0);
    delitem(rt, stable, key).expect("delete remains uncacheable");
    assert_eq!(keys_version(rt, stable), 0);
    clear(rt, stable);
    setitem(rt, stable, key, i(5)).expect("rebuild remains uncacheable");
    assert_eq!(keys_version(rt, stable), 0);
    assert_eq!(rt.new_type_version(), 0);
    // No stale index is used after the version becomes zero: zero is never a cache hit.
    rt.collect();
    rt.heap().verify().expect("heap");
}

/// A one-entry literal attached as descriptor metadata keeps sharing its template's keys.
/// Removing the described key from the owner (`del`, the fast delete, `clear`) empties that
/// literal alone: the template and its other literals keep the key, and the emptied table
/// takes a descriptor again. A literal of more entries keeps its layout, which read caches
/// prove its other keys by, and describes the removed key with `None`.
#[test]
fn removals_empty_a_shared_descriptor_literal_in_place() {
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 8, |rt, roots| {
        let message = intern::intern_static(rt, "message").unwrap();
        roots.set(0, message);
        let other = intern::intern_static(rt, "other").unwrap();
        roots.set(1, other);
        roots.set(2, literal_template(rt, [message].into_iter()).unwrap());
        for index in 0..4 {
            roots.set(3 + index, new(rt).unwrap());
            let owner = Gc::<Dict>::exact(roots[3 + index]).unwrap();
            setitem(rt, owner, message, i(1)).unwrap();
            setitem(rt, owner, other, i(2)).unwrap();
        }
        let owner = |roots: &abi::RootSlots<'_>, index: usize| Gc::<Dict>::exact(roots[3 + index]).unwrap();
        for index in 0..3 {
            let described = literal(rt, Gc::downcast(roots[2]).unwrap(), &[i(6)]);
            super::set_metadata(rt, owner(roots, index), described).unwrap();
        }
        delitem(rt, owner(roots, 0), message).unwrap();
        assert_eq!(super::remove_fast(rt, owner(roots, 1), message), Some(true));
        clear(rt, owner(roots, 2));
        for index in 0..3 {
            let described = super::metadata(owner(roots, index)).expect("still attached");
            assert_eq!(super::len(described), 0);
            assert_eq!(lookup(rt, described, message).unwrap(), None);
        }
        let fresh = literal(rt, Gc::downcast(roots[2]).unwrap(), &[i(7)]);
        assert_eq!(lookup(rt, fresh, message).unwrap(), Some(i(7)));
        let emptied = super::metadata(owner(roots, 0)).unwrap();
        setitem(rt, emptied, message, i(3)).unwrap();
        assert_eq!(lookup(rt, emptied, message).unwrap(), Some(i(3)));

        roots.set(7, literal_template(rt, [message, other].into_iter()).unwrap());
        let pair = literal(rt, Gc::downcast(roots[7]).unwrap(), &[i(4), i(5)]);
        super::set_metadata(rt, owner(roots, 3), pair).unwrap();
        let layout = pair.shape.get();
        assert_ne!(layout, 0);
        delitem(rt, owner(roots, 3), message).unwrap();
        assert_eq!(pair.shape.get(), layout);
        assert_eq!(lookup(rt, pair, message).unwrap(), Some(Value::NONE));
        assert_eq!(lookup(rt, pair, other).unwrap(), Some(i(5)));
        let again = literal(rt, Gc::downcast(roots[7]).unwrap(), &[i(8), i(9)]);
        assert_eq!(lookup(rt, again, message).unwrap(), Some(i(8)));
        rt.collect();
        rt.heap().verify().expect("heap");
    });
}

/// Objects of one layout given the same accessor share one accessor form through the
/// transition table, whether the key is new (a buffer for a full literal, a spare inline
/// word for the literals its site makes afterwards) or an existing data key; other
/// attributes lead elsewhere; a redefinition with the same attributes keeps the form; a key
/// change gives one object its own table and descriptors and leaves its siblings shared.
#[test]
fn defined_accessors_share_one_form_per_transition() {
    use super::{define_accessor, len, metadata, metadata_shared, shared_layout_version};
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 13, |rt, roots| {
        let names = ["base", "extra", "total", "other"].map(|name| intern::intern_static(rt, name).unwrap());
        let [base, extra, total, other] = names;
        roots.set(0, literal_template(rt, [base, extra].into_iter()).unwrap());
        roots.set(1, literal_template(rt, [base, total, extra].into_iter()).unwrap());
        let (info, hidden) = (i(11), i(8));
        // An accessor's word as stored; every ordinary read of the entry shows `undefined`.
        let word = |dict: Gc<Dict>, key: Value| {
            let index = str_entry_index(dict, Gc::exact(key).unwrap()).expect("entry");
            // SAFETY: the probe just found this live entry.
            unsafe { super::slot_word(dict, index) }
        };
        let make = |rt: &mut Rt, roots: &mut abi::RootSlots<'_>, slot: usize, wide: bool| {
            let object = if wide {
                literal(rt, Gc::downcast(roots[1]).unwrap(), &[i(1), i(0), i(2)])
            } else {
                literal(rt, Gc::downcast(roots[0]).unwrap(), &[i(1), i(2)])
            };
            roots.set(slot, object.value(rt));
            object
        };
        // No spare word: the values move to a buffer and the key is appended.
        let a = make(rt, roots, 2, false);
        let b = make(rt, roots, 3, false);
        assert!(define_accessor(rt, a, total, info, i(70)).unwrap());
        assert!(define_accessor(rt, b, total, info, i(71)).unwrap());
        let shared = shared_layout_version(a);
        assert_ne!(shared, 0);
        assert_eq!(shared_layout_version(b), shared);
        assert!(metadata_shared(a) && metadata(a) == metadata(b));
        assert_eq!(a.mode.get(), super::SHARED_ACCESSOR_MODE | super::MODE_BUFFERED_VALUES);
        assert_eq!((a.shape.get(), keys_version(rt, a)), (0, 0));
        assert_eq!((len(a), str_entry_index(a, Gc::exact(total).unwrap())), (3, Some(2)));
        assert_eq!((word(a, total), word(b, total)), (i(70), i(71)));
        assert_eq!(lookup(rt, a, total).unwrap(), Some(Value::UNDEFINED));
        assert_eq!(super::next_item(a, &mut 2), Some((total, Value::UNDEFINED)));
        assert_eq!(lookup(rt, b, extra).unwrap(), Some(i(2)));
        assert_eq!(lookup(rt, metadata(a).unwrap(), total).unwrap(), Some(info));
        // The same attributes again keep the form and replace the word.
        assert!(define_accessor(rt, a, total, info, i(72)).unwrap());
        assert_eq!((shared_layout_version(a), word(a, total)), (shared, i(72)));
        // Other attributes, and a second accessor, are other forms; both orders differ.
        let c = make(rt, roots, 4, false);
        assert!(define_accessor(rt, c, total, hidden, i(73)).unwrap());
        assert_ne!(shared_layout_version(c), shared);
        assert!(define_accessor(rt, a, other, info, i(74)).unwrap());
        assert!(define_accessor(rt, b, other, info, i(75)).unwrap());
        assert_eq!(shared_layout_version(a), shared_layout_version(b));
        assert_ne!(shared_layout_version(a), shared);
        let d = make(rt, roots, 5, false);
        assert!(define_accessor(rt, d, other, info, i(76)).unwrap());
        assert!(define_accessor(rt, d, total, info, i(77)).unwrap());
        assert_ne!(shared_layout_version(d), shared_layout_version(a));
        assert_eq!((len(d), word(d, total), word(d, other)), (4, i(77), i(76)));
        // An existing data key converts in place, inline.
        let e = make(rt, roots, 6, true);
        let f = make(rt, roots, 7, true);
        assert!(define_accessor(rt, e, total, info, i(78)).unwrap());
        assert!(define_accessor(rt, f, total, info, i(79)).unwrap());
        assert_eq!(shared_layout_version(e), shared_layout_version(f));
        assert_eq!(str_entry_index(e, Gc::exact(total).unwrap()), Some(1));
        assert_eq!((word(e, total), lookup(rt, e, extra).unwrap()), (i(78), Some(i(2))));
        rt.collect();
        rt.heap().verify().expect("heap");
        // A key change privatizes one object; its sibling and the next object stay shared.
        delitem(rt, a, base).unwrap();
        assert!(!metadata_shared(a) && shared_layout_version(a) == 0);
        // Its accessors' halves moved to its own descriptors: `(attributes, getter, setter)`.
        let described = lookup(rt, metadata(a).unwrap(), other).unwrap().and_then(Gc::<crate::tuple::Tuple>::exact).expect("descriptor");
        assert_eq!(crate::tuple::as_slice(&described), [info, i(74), Value::UNDEFINED]);
        assert_eq!((lookup(rt, a, total).unwrap(), lookup(rt, a, other).unwrap()), (Some(Value::UNDEFINED), Some(Value::UNDEFINED)));
        assert!(!define_accessor(rt, a, extra, info, i(80)).unwrap());
        assert!(metadata_shared(b) && lookup(rt, b, base).unwrap() == Some(i(1)));
        // The site's later literals have room: the same form, its word inline.
        let g = make(rt, roots, 8, false);
        assert!(define_accessor(rt, g, total, info, i(81)).unwrap());
        assert_eq!((shared_layout_version(g), g.mode.get()), (shared, super::SHARED_ACCESSOR_MODE));
        assert_eq!((word(g, total), lookup(rt, g, extra).unwrap()), (i(81), Some(i(2))));
        // A literal's accessor form has inline receivers only; a defined one's may have
        // either storage, and says so to the readers that pick the load.
        let owner_of = |dict| super::shared_layout_owner(dict).expect("shared layout");
        assert!(!super::shared_layout_inline(owner_of(b)) && !super::shared_layout_inline(owner_of(g)));
        let written = make(rt, roots, 12, true);
        assert!(super::share_accessors(rt, written, &[1], info).unwrap());
        assert!(super::shared_layout_inline(owner_of(written)));
        assert!(define_accessor(rt, written, other, info, i(83)).unwrap());
        assert!(!super::shared_layout_inline(owner_of(written)));
        assert_eq!(word(written, other), i(83));
        // An accessor past a form's first 64 entries is not shared: the form's bit set,
        // which every entry read consults, covers no later entry.
        let names: Vec<Value> = (0..70)
            .map(|index| intern::intern_static(rt, Box::leak(format!("m{index}").into_boxed_str())).unwrap())
            .collect();
        let long = super::literal_template(rt, names.iter().copied()).unwrap();
        roots.set(9, long);
        let values = [i(0); 70];
        let late = literal(rt, Gc::downcast(long).unwrap(), &values);
        assert!(!super::share_accessors(rt, late, &[3, 64], info).unwrap());
        assert!(late.shape.get() != 0 && metadata(late).is_none());
        assert!(super::share_accessors(rt, late, &[3, 63], info).unwrap());
        assert_eq!(super::next_item(late, &mut 63), Some((names[63], Value::UNDEFINED)));
        assert_eq!(lookup(rt, late, names[62]).unwrap(), Some(i(0)));
        // A computed spelling of the key takes the same edge.
        let spelled = string::from_str(rt, "total").unwrap();
        roots.set(9, spelled);
        let h = make(rt, roots, 10, false);
        assert!(define_accessor(rt, h, spelled, info, i(82)).unwrap());
        assert_eq!(shared_layout_version(h), shared);
        // Changing one accessor's attributes back and forth learns no transition: the
        // object takes its own table at the first change and the shared table stays bounded.
        let edges = super::literal::accessor_edge_count(rt);
        for round in 0..5000 {
            let toggled = make(rt, roots, 10, false);
            assert!(define_accessor(rt, toggled, total, info, i(1)).unwrap());
            assert!(!define_accessor(rt, toggled, total, if round % 2 == 0 { hidden } else { i(9) }, i(2)).unwrap());
            assert!(metadata_shared(toggled));
        }
        assert_eq!(super::literal::accessor_edge_count(rt), edges);
        // Past the compact width an object keeps what it has and declines.
        let wide = make(rt, roots, 11, false);
        for index in 0..super::MAX_JS_SHAPE_KEYS {
            let key = string::from_str(rt, &format!("k{index}")).unwrap();
            let taken = define_accessor(rt, wide, key, info, i(index as i64)).unwrap();
            assert_eq!(taken, index + 2 < super::MAX_JS_SHAPE_KEYS, "key {index}");
            if !taken {
                break;
            }
        }
        assert_eq!(len(wide), super::MAX_JS_SHAPE_KEYS);
        assert_eq!(lookup(rt, wide, extra).unwrap(), Some(i(2)));
        rt.collect();
        rt.heap().verify().expect("heap");
        assert_eq!((word(h, total), word(d, other)), (i(82), i(76)));
        // A store by a raw writer over an accessor's entry leaves the accessor described and
        // the entry an ordinary word; a copy holds no halves.
        let copied = Gc::<Dict>::exact(super::copy(rt, h).unwrap()).unwrap();
        assert_eq!((lookup(rt, copied, total).unwrap(), metadata(copied).is_none()), (Some(Value::UNDEFINED), true));
        setitem(rt, h, total, i(5)).unwrap();
        assert!(!metadata_shared(h));
        assert_eq!(lookup(rt, h, total).unwrap(), Some(i(5)));
        let described = lookup(rt, metadata(h).unwrap(), total).unwrap().and_then(Gc::<crate::tuple::Tuple>::exact).expect("descriptor");
        assert_eq!(crate::tuple::as_slice(&described), [info, i(82), Value::UNDEFINED]);
    });
}

/// Int keys stored and counted through the plain-table path (`set_fast`, `increment_counter`,
/// `setitem`) keep the general path's results: colliding buckets, reused deleted buckets,
/// growth, the first equal key (a bool or float equal to an int), insertion order, a fresh
/// keys version after a key change, and the counters' refusals.
#[test]
fn plain_int_stores_and_counters_match_the_general_table() {
    use super::{increment_counter, len, pop_ordered_end, set_fast};
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 2, |rt, roots| {
        roots.set(0, new(rt).unwrap());
        let dict = Gc::<Dict>::exact(roots[0]).unwrap();
        // Keys 0, 64, 128, ... share their low bits: every table size probes past them.
        for n in 0..300 {
            set_fast(rt, dict, i(n * 64), i(n)).unwrap().unwrap();
        }
        for n in (0..300).step_by(3) {
            delitem(rt, dict, i(n * 64)).unwrap();
        }
        for n in 0..300 {
            let count = increment_counter(rt, dict, i(n * 64)).unwrap().unwrap();
            assert_eq!(count, if n % 3 == 0 { i(1) } else { i(n + 1) });
        }
        assert_eq!(len(dict), 300);
        for n in 0..300 {
            assert_eq!(lookup(rt, dict, i(n * 64)).unwrap(), Some(if n % 3 == 0 { i(1) } else { i(n + 1) }));
        }
        // The deleted keys came back last, in the order they were counted.
        assert_eq!(pop_ordered_end(rt, dict, true).unwrap(), Some((i(297 * 64), i(1))));

        // An equal key of another type finds the first key, which stays.
        set_fast(rt, dict, Value::TRUE, i(7)).unwrap().unwrap();
        set_fast(rt, dict, i(1), i(8)).unwrap().unwrap();
        assert_eq!(increment_counter(rt, dict, Value::from_f64(1.0)).unwrap().unwrap(), i(9));
        assert_eq!(increment_counter(rt, dict, i(1)).unwrap().unwrap(), i(10));
        assert_eq!(pop_ordered_end(rt, dict, true).unwrap(), Some((Value::TRUE, i(10))));

        // A key change after a cache asked drops the version.
        let version = keys_version(rt, dict);
        set_fast(rt, dict, i(-5), i(0)).unwrap().unwrap();
        assert_eq!(dict.keys_version.get(), 0);
        assert_ne!(keys_version(rt, dict), version);

        // A counter declines, changing nothing, at a value that is not a small int or would
        // leave the immediate range.
        roots.set(1, crate::int::from_i128(rt, 1_i128 << 70).unwrap());
        set_fast(rt, dict, i(-6), roots[1]).unwrap().unwrap();
        assert!(increment_counter(rt, dict, i(-6)).is_none());
        let top = (1..63)
            .rev()
            .find_map(|bits| Value::int((1_i64 << bits) - 1))
            .expect("an immediate range");
        assert!(Value::int(top.as_int() + 1).is_none());
        setitem(rt, dict, i(-7), top).unwrap();
        assert!(increment_counter(rt, dict, i(-7)).is_none());
        assert_eq!(lookup(rt, dict, i(-7)).unwrap(), Some(top));
        assert_eq!(lookup(rt, dict, i(-6)).unwrap(), Some(roots[1]));
    });
}

/// String keys stored and counted through the plain string-only path (`store_string`,
/// `increment_counter`, `insert_counter_one`) preserve fresh non-identical equal keys,
/// deletions, growth across index widths, wide Unicode keys, version invalidation, and
/// non-int/overflow refusals.
#[test]
fn plain_str_stores_and_counters_match_the_general_table() {
    use super::{increment_counter, insert_counter_one, len, set_fast};
    let mut runtime = TestRuntime::new();
    abi::rooted(&mut *runtime.rt, 4, |rt, roots| {
        roots.set(0, new(rt).unwrap());
        let dict = Gc::<Dict>::exact(roots[0]).unwrap();
        // Grow past the 1-byte index boundary (256 buckets -> 512 buckets, u16 index).
        for n in 0..300 {
            let label = format!("kmer_{n:04}_tail");
            roots.set(1, string::from_str(rt, &label).unwrap());
            assert_eq!(insert_counter_one(rt, dict, roots[1]).unwrap().unwrap(), i(1));
        }
        assert_eq!(len(dict), 300);
        // Distinct equal strings hit existing entries without duplicating keys.
        for n in (0..300).step_by(3) {
            let label = format!("kmer_{n:04}_tail");
            roots.set(1, string::from_str(rt, &label).unwrap());
            assert_eq!(insert_counter_one(rt, dict, roots[1]).unwrap().unwrap(), Value::UNBOUND);
            assert_eq!(increment_counter(rt, dict, roots[1]).unwrap().unwrap(), i(2));
        }
        // Delete a subset and re-count them with fresh equal strings.
        for n in (0..300).step_by(5) {
            let label = format!("kmer_{n:04}_tail");
            roots.set(1, string::from_str(rt, &label).unwrap());
            delitem(rt, dict, roots[1]).unwrap();
        }
        for n in (0..300).step_by(5) {
            let label = format!("kmer_{n:04}_tail");
            roots.set(1, string::from_str(rt, &label).unwrap());
            assert_eq!(increment_counter(rt, dict, roots[1]).unwrap().unwrap(), i(1));
        }
        assert_eq!(len(dict), 300);
        // Wide Unicode (UCS-2 / UCS-4) strings work through both store and counter paths.
        roots.set(1, string::from_str(rt, "αβγ_中文_🚀").unwrap());
        roots.set(2, string::from_str(rt, "αβγ_中文_🚀").unwrap());
        assert_eq!(increment_counter(rt, dict, roots[1]).unwrap().unwrap(), i(1));
        assert_eq!(increment_counter(rt, dict, roots[2]).unwrap().unwrap(), i(2));
        assert_eq!(lookup(rt, dict, roots[2]).unwrap(), Some(i(2)));
        // Version invalidation on append.
        let version = keys_version(rt, dict);
        roots.set(1, string::from_str(rt, "brand_new_key").unwrap());
        set_fast(rt, dict, roots[1], i(9)).unwrap().unwrap();
        assert_eq!(dict.keys_version.get(), 0);
        assert_ne!(keys_version(rt, dict), version);
        // Refusal on bool/non-int/overflow without mutating the entry.
        roots.set(1, string::from_str(rt, "bool_val").unwrap());
        set_fast(rt, dict, roots[1], Value::TRUE).unwrap().unwrap();
        assert!(increment_counter(rt, dict, roots[1]).is_none());
        assert_eq!(lookup(rt, dict, roots[1]).unwrap(), Some(Value::TRUE));
        let top = (1..63)
            .rev()
            .find_map(|bits| Value::int((1_i64 << bits) - 1))
            .expect("an immediate range");
        roots.set(1, string::from_str(rt, "max_val").unwrap());
        setitem(rt, dict, roots[1], top).unwrap();
        assert!(increment_counter(rt, dict, roots[1]).is_none());
        assert_eq!(lookup(rt, dict, roots[1]).unwrap(), Some(top));
        // Widening to a mixed table still counts strings and ints accurately.
        set_fast(rt, dict, i(42), i(10)).unwrap().unwrap();
        assert_eq!(increment_counter(rt, dict, i(42)).unwrap().unwrap(), i(11));
        assert_eq!(increment_counter(rt, dict, roots[2]).unwrap().unwrap(), i(3));
    });
}
