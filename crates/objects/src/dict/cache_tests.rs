use core::ptr::{NonNull, null_mut};
use std::env;

use abi::{Thread, Value};
use gc::{HeapConfig, Liveness, RootSource, Roots};

use crate::{Exc, Gc, Hooks, PyResult, Rt, RtConfig, call, intern, string};

use super::{Dict, clear, delitem, keys_version, new, setitem, str_entry_index, value_at};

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
