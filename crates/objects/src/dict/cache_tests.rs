use core::ptr::{NonNull, null_mut};
use std::env;

use abi::{Thread, Value};
use gc::{HeapConfig, Liveness, RootSource, Roots};

use crate::{Exc, Gc, Hooks, PyResult, Rt, RtConfig, call, intern, string};

use super::{Dict, clear, delitem, new, setitem, str_entry_index, value_at};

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
        let rt = Rt::new(thread, config, Hooks { call: call_hook }).expect("heap");
        let mut rt = Box::new(rt);
        let mut roots = Box::new(RuntimeRoots { rt: &raw mut *rt });
        let source: NonNull<dyn RootSource> = NonNull::from(&mut *roots);
        // SAFETY: both boxes stay alive and stable until Drop removes this source.
        unsafe { rt.heap_mut().set_root_source(Some(source)) };
        rt.bootstrap().expect("bootstrap");
        Self { rt, roots }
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
fn exhausted_key_version_counter_never_reuses_tags_or_issues_cache_poison() {
    let mut runtime = TestRuntime::new();
    let rt = &mut *runtime.rt;
    let key = intern::intern_static(rt, "exhaustion_key").expect("interned key");
    let extra = intern::intern_static(rt, "extra_key").expect("interned key");
    let text = Gc::<string::Str>::downcast(key).expect("str");
    let stable = Gc::<Dict>::downcast(new(rt).expect("dict")).expect("dict");
    setitem(rt, stable, key, i(1)).expect("initial key");
    let stable_version = stable.keys_version.get();
    let index = str_entry_index(stable, text).expect("index");
    rt.next_type_version = u32::MAX - 1;
    setitem(rt, stable, key, i(2)).expect("value-only update");
    assert_eq!(stable.keys_version.get(), stable_version);
    assert_eq!(rt.next_type_version, u32::MAX - 1);
    // SAFETY: only the value changed; the original nonzero key version still matches.
    assert_eq!(unsafe { value_at(stable, index) }, i(2));

    let last = Gc::<Dict>::downcast(new(rt).expect("last cacheable dict")).expect("dict");
    assert_eq!(last.keys_version.get(), u32::MAX - 1);
    assert_ne!(last.keys_version.get(), stable_version);
    let exhausted = Gc::<Dict>::downcast(new(rt).expect("uncacheable dict")).expect("dict");
    assert_eq!(exhausted.keys_version.get(), 0);
    assert_eq!(rt.new_type_version(), 0);
    setitem(rt, last, key, i(3)).expect("structural mutation exhausts last tag");
    assert_eq!(last.keys_version.get(), 0);
    setitem(rt, stable, extra, i(4)).expect("previously cacheable dict invalidated");
    assert_eq!(stable.keys_version.get(), 0);
    delitem(rt, stable, key).expect("delete remains uncacheable");
    assert_eq!(stable.keys_version.get(), 0);
    clear(rt, stable);
    setitem(rt, stable, key, i(5)).expect("rebuild remains uncacheable");
    assert_eq!(stable.keys_version.get(), 0);
    assert_eq!(rt.new_type_version(), 0);
    // No stale index is used after the version becomes zero: zero is never a cache hit.
    rt.collect();
    rt.heap().verify().expect("heap");
}
