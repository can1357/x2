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
fn literal_bucket_clone_preserves_collision_chains_through_deletion() {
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
    assert_ne!(a.mode.get() & super::MODE_COLLISIONS, 0);
    delitem(rt, a, first).unwrap();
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
fn ordered_moves_remember_young_values_at_their_new_entry() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let dict = Gc::<Dict>::downcast(new(rt).expect("dict")).expect("dict");
    for key in 0..320 {
        setitem(rt, dict, i(key), i(key)).expect("insert");
    }
    rt.collect();
    let buffer = dict.entries.get();
    let young = string::from_str(rt, "young tail").expect("string");
    setitem(rt, dict, i(0), young).expect("replace first value");
    assert!(super::move_ordered_key(rt, dict, i(0), true).expect("move to tail"));
    assert_eq!(dict.entries.get(), buffer, "move used the spare tail entry");
    rt.heap()
        .verify()
        .expect("destination card remembers the young value");
    rt.heap_mut().collect_young();

    let young = string::from_str(rt, "young head").expect("string");
    setitem(rt, dict, i(0), young).expect("replace tail value");
    assert!(super::move_ordered_key(rt, dict, i(0), false).expect("move to head"));
    assert_eq!(dict.entries.get(), buffer, "move reused the leading hole");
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
