//! Core of the C API: statics, mirror caching, immediates, C references as roots, release of
//! mirrors after their objects die, pins, and extension-instance companions
//! (`docs/contracts/capi.md` §4-§6, §9-§10).

use core::ffi::c_int;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use abi::Value;
use capi::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, PyFloatObject, PyObject, PyTypeObject, PyVarObject,
};
use capi::mirror::{self, MirrorFlags, MirrorKind};
use capi::pins::PinKey;
use capi::refcnt::{
    PyUnstable_Object_IsUniqueReferencedTemporary, PyUnstable_Object_IsUniquelyReferenced,
};
use capi::{CallScope, refcnt, statics};
use objects::string::{self, Str};
use objects::typeops::{self, ForeignTypeSpec};
use objects::{BuiltinType, CObject, Gc, InstanceLayout, Rt, TypeFlags, cobject, dict, tuple};
use vm::{Interpreter, VmConfig, VmThread};

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

/// A deterministic interpreter bound to the C API.
fn interpreter(gc_stress: bool) -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig {
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        gc_stress,
        ..VmConfig::default()
    })
    .expect("interpreter starts");
    capi::init(interp.main_context_mut()).expect("the C API binds");
    interp
}

/// A fresh `str` of `text`.
fn text(rt: &mut Rt, text: &str) -> Value {
    string::from_str(rt, text).expect("str allocates")
}

/// The contents of a `str` value.
fn contents(value: Value) -> String {
    Gc::<Str>::downcast(value).expect("a str").to_string()
}

#[test]
fn singletons_and_small_ints_are_static_and_immortal() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        assert_eq!(mirror::new_ref(rt, Value::NONE), statics::none());
        assert_eq!(mirror::new_ref(rt, Value::TRUE), statics::true_object());
        assert_eq!(mirror::new_ref(rt, Value::FALSE), statics::false_object());
        assert_eq!(mirror::new_ref(rt, Value::ELLIPSIS), statics::ellipsis());
        assert_eq!(
            mirror::new_ref(rt, Value::NOT_IMPLEMENTED),
            statics::not_implemented()
        );
        for n in [-5_i64, 0, 1, 256, 1024] {
            let value = Value::int(n).expect("small");
            let op = mirror::new_ref(rt, value);
            assert_eq!(Some(op), statics::small_int(n));
            assert_eq!(
                mirror::value(rt, op).expect("value").to_bits(),
                value.to_bits()
            );
            assert!(refcnt::is_immortal(op));
            refcnt::decref(op);
            assert_eq!((*op).ob_refcnt, _Py_STATIC_IMMORTAL_INITIAL_REFCNT);
        }
        assert_eq!(statics::small_int(1025), None);
        assert_eq!(statics::small_int(-6), None);
        assert_eq!(capi::refcnt::Py_IsNone(statics::none()), 1);
        assert_eq!(capi::refcnt::Py_IsTrue(statics::true_object()), 1);
        assert_eq!(capi::refcnt::Py_IsFalse(statics::true_object()), 0);
        assert!(!mirror::has_head(statics::none()));
        assert_eq!(
            mirror::value(rt, statics::false_object())
                .expect("value")
                .to_bits(),
            Value::FALSE.to_bits()
        );
    }
}

#[test]
fn heap_values_have_one_cached_mirror() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let value = text(rt, "hello");
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let first = mirror::new_ref(rt, value);
        let second = mirror::new_ref(rt, value);
        assert_eq!(first, second);
        assert_eq!(refcnt::count(first), 2);
        assert!(mirror::has_head(first));
        assert_ne!(mirror::flags_of(first) & MirrorFlags::BOUND, 0);
        assert_eq!(
            mirror::value(rt, first).expect("value").to_bits(),
            value.to_bits()
        );
        assert_eq!(mirror::lookup(value), Some(first));
        refcnt::decref(first);
        refcnt::decref(second);
        assert_eq!(refcnt::count(first), 0);
        // The mirror outlives its count while the object lives (stored-then-released pointers).
        assert_eq!(mirror::lookup(value), Some(first));
        assert_eq!(capi::refcnt::Py_REFCNT(first), 0);
        assert_eq!(
            capi::refcnt::PyUnstable_Object_IsUniquelyReferenced(first),
            0
        );
        let again = mirror::new_ref(rt, value);
        assert_eq!(again, first);
        assert_eq!(refcnt::count(again), 1);
        refcnt::decref(again);
    }
}

#[test]
fn immediates_get_fresh_mirrors() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let big = Value::int(1 << 40).expect("immediate");
    let float = Value::from_f64(2.5);
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let scope = CallScope::enter(rt);
        let rt = capi::rt();
        let first = mirror::new_ref(rt, big);
        let second = mirror::new_ref(rt, big);
        assert_ne!(first, second);
        assert_ne!(mirror::flags_of(first) & MirrorFlags::IMMEDIATE, 0);
        assert_eq!(
            mirror::value(rt, first).expect("value").to_bits(),
            big.to_bits()
        );
        let real = mirror::new_ref(rt, float);
        assert_eq!((*mirror::head(real)).kind, MirrorKind::Float);
        assert_eq!((*real.cast::<PyFloatObject>()).ob_fval, 2.5);
        assert_eq!(
            mirror::value(rt, real).expect("value").to_bits(),
            float.to_bits()
        );
        // Released inside the scope: still readable until the outermost scope exits.
        refcnt::decref(first);
        assert_eq!(
            mirror::value(rt, first)
                .expect("drained, not freed")
                .to_bits(),
            big.to_bits()
        );
        refcnt::decref(second);
        refcnt::decref(real);
        drop(scope);
    }
}

/// A mirror of a fresh str, with no x2 reference left once this frame is gone.
#[inline(never)]
fn held_only_by_c(rt: &mut Rt, content: &str) -> usize {
    let value = text(rt, content);
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe { mirror::new_ref(rt, value) }.addr()
}

/// Creates a zero-count mirror and returns its Python value to the caller.
#[inline(never)]
fn released_by_c(rt: &mut Rt, index: usize) -> Value {
    let value = text(rt, &format!("released {index}"));
    // SAFETY: the C API is bound and the new reference belongs to us.
    unsafe {
        let op = mirror::new_ref(rt, value);
        refcnt::decref(op);
    }
    value
}

/// Checks that a C reference keeps its object alive across collections.
fn check_c_references_are_roots(vm: &mut VmThread) {
    let content = "kept alive only by a C reference";
    let op = held_only_by_c(&mut vm.rt, content) as *mut PyObject;
    for _ in 0..3 {
        vm.rt.collect();
        vm.service_collector_queues().expect("queues");
    }
    // SAFETY: the C reference keeps the mirror and its object alive.
    unsafe {
        let value = mirror::value(&mut vm.rt, op).expect("still bound");
        assert_eq!(contents(value), content);
        refcnt::decref(op);
    }
}

#[test]
fn c_references_keep_objects_alive() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    check_c_references_are_roots(vm);
}

#[test]
fn c_references_keep_objects_alive_under_gc_stress() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    check_c_references_are_roots(vm);
}

#[test]
fn mirrors_are_released_after_their_objects_die() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let before = capi::binding_count();
    for index in 0..64 {
        released_by_c(&mut vm.rt, index);
    }
    assert_eq!(capi::binding_count(), before + 64);
    vm.rt.collect();
    vm.service_collector_queues().expect("queues");
    let after = capi::binding_count();
    // Stale native-stack words may keep a few alive for one more collection (gc.md).
    assert!(
        after <= before + 8,
        "{} of 64 mirrors survived",
        after - before
    );
}

#[test]
fn a_minor_releases_the_bindings_of_finalized_objects_it_reclaims() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    vm.rt.collect();
    vm.service_collector_queues().expect("queues");
    let before = capi::binding_count();
    let addresses: Vec<_> = (0..32)
        .map(|i| {
            let object = released_by_c(&mut vm.rt, i);
            vm.rt.register_finalizer(object);
            object.addr()
        })
        .collect();
    vm.rt.heap_mut().collect_young();
    assert!(vm.rt.heap().finalizers_pending() > 0);
    assert_eq!(capi::binding_count(), before + addresses.len());
    while vm.rt.heap_mut().pop_finalizer().is_some() {}
    vm.rt.heap_mut().collect_young();
    // A spilled native word may still root an object; its binding must survive too.
    // No allocation reuses an address between the sweep and this count.
    let survivors = addresses
        .iter()
        .filter(|&&addr| vm.rt.heap().object_containing(addr).is_some())
        .count();
    assert!(survivors < addresses.len());
    assert_eq!(capi::binding_count(), before + survivors);
}

#[test]
fn pins_keep_borrowed_results_valid() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let first = Value::int(1 << 41).expect("immediate");
    let second = Value::int(1 << 42).expect("immediate");
    let owner_value = tuple::from_slice(rt, &[first, second]).expect("tuple");
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let owner = mirror::new_ref(rt, owner_value);
        let borrowed = mirror::borrow_in(rt, owner, PinKey::Index(0), first);
        assert!(!borrowed.is_null());
        assert_eq!(refcnt::count(borrowed), 1, "the pin is the only reference");
        assert_eq!(
            mirror::borrow_in(rt, owner, PinKey::Index(0), first),
            borrowed
        );
        rt.collect();
        assert_eq!(
            mirror::value(rt, borrowed).expect("pinned").to_bits(),
            first.to_bits()
        );
        let other = mirror::borrow_in(rt, owner, PinKey::Index(1), second);
        assert_ne!(other, borrowed);
        assert_eq!(capi::pins::get(owner, PinKey::Index(1)), other);
        let static_result = mirror::borrow_in(rt, owner, PinKey::Index(2), Value::NONE);
        assert_eq!(static_result, statics::none());
        refcnt::decref(owner);
    }
}

/// Deallocations run by [`test_dealloc`].
static DEALLOCS: AtomicUsize = AtomicUsize::new(0);

/// `tp_dealloc` of the test extension type: counts and frees the block.
unsafe extern "C" fn test_dealloc(op: *mut PyObject) {
    DEALLOCS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: called by the C API with a dying headed block on the interpreter thread.
    unsafe { mirror::free_object(capi::rt(), op) };
}

/// A statically allocated extension type over `object` with a 32-byte instance.
static mut TEST_TYPE: PyTypeObject = PyTypeObject {
    ob_base: PyVarObject {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: core::ptr::null_mut(),
        },
        ob_size: 0,
    },
    tp_name: c"capi_test.Native".as_ptr(),
    tp_basicsize: 32,
    tp_dealloc: Some(test_dealloc),
    ..PyTypeObject::ZERO
};

/// Binds [`TEST_TYPE`] to a fresh x2 type (what `PyType_Ready` will do).
fn bind_test_type(rt: &mut Rt) {
    let namespace = dict::new(rt).expect("dict");
    let namespace = Gc::<dict::Dict>::downcast(namespace).expect("a dict");
    let name = text(rt, "capi_test.Native");
    let qualname = text(rt, "Native");
    let module = text(rt, "capi_test");
    let metatype = rt.ty(BuiltinType::Type);
    let ty = typeops::new_foreign_type(
        rt,
        &ForeignTypeSpec {
            name,
            qualname,
            module,
            doc: Value::NONE,
            metatype,
            bases: &[],
            layout: cobject::layout(0, InstanceLayout::NO_FIELD, 32),
            flags: TypeFlags::NONE,
            namespace,
            native_data: Value::UNBOUND,
            c_sizes: None,
        },
    )
    .expect("type");
    let value = ty.value(rt);
    // SAFETY: the C API is bound; the static type is ours.
    unsafe {
        capi::add_root(value);
        TEST_TYPE.tp_cache = ty.as_ptr().cast();
    }
}

/// A block of the test type, crossed into Python and released by C: only its companion
/// (unreachable once this frame is gone) keeps it.
#[inline(never)]
fn native_owned_by_companion(rt: &mut Rt) -> usize {
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op =
            mirror::alloc_object(rt, 32, MirrorKind::Native, &raw mut TEST_TYPE).expect("block");
        (*mirror::head(op)).flags |= MirrorFlags::NATIVE;
        let companion = mirror::value(rt, op).expect("companion");
        let object = Gc::<CObject>::downcast(companion).expect("a CObject companion");
        assert_eq!(object.block(), op.addr());
        assert_eq!(mirror::new_ref(rt, companion), op);
        refcnt::decref(op);
        refcnt::decref(op);
        assert_eq!(
            DEALLOCS.load(Ordering::SeqCst),
            1,
            "bound blocks wait for the companion"
        );
        op.addr()
    }
}

#[test]
fn extension_instances_are_deallocated_when_their_companion_dies() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    bind_test_type(&mut vm.rt);
    DEALLOCS.store(0, Ordering::SeqCst);
    // An unbound block is deallocated at its last reference, as in CPython.
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = mirror::alloc_object(&mut vm.rt, 32, MirrorKind::Native, &raw mut TEST_TYPE)
            .expect("block");
        (*mirror::head(op)).flags |= MirrorFlags::NATIVE;
        refcnt::decref(op);
    }
    assert_eq!(DEALLOCS.load(Ordering::SeqCst), 1);
    let mut freed = false;
    native_owned_by_companion(&mut vm.rt);
    for _ in 0..4 {
        vm.rt.collect();
        vm.service_collector_queues().expect("queues");
        if DEALLOCS.load(Ordering::SeqCst) == 2 {
            freed = true;
            break;
        }
    }
    assert!(freed, "the binding sweep queued the C deallocator");
}

/// `Py_SIZE` reads `ob_size` of objects without the live-size flag.
#[test]
fn py_size_reads_ob_size() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = mirror::alloc_object(
            &mut vm.rt,
            size_of::<PyVarObject>(),
            MirrorKind::Object,
            mirror::placeholder_type(),
        )
        .expect("object");
        capi::refcnt::Py_SET_SIZE(op.cast(), 7);
        assert_eq!(capi::refcnt::Py_SIZE(op), 7);
        let type_check: c_int = capi::refcnt::Py_IS_TYPE(op, mirror::placeholder_type());
        assert_eq!(type_check, 1);
        refcnt::decref(op);
    }
}

/// The uniqueness queries agree with `Py_REFCNT` and never call an object visible to Python
/// unique (ADR 0073).
#[test]
fn uniqueness_queries_are_consistent() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let bound = text(rt, "visible to Python");
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        // A C-primary object with one C reference is unique.
        let fresh = mirror::alloc_object(
            rt,
            size_of::<PyVarObject>(),
            MirrorKind::Object,
            mirror::placeholder_type(),
        )
        .expect("object");
        assert_eq!(capi::refcnt::Py_REFCNT(fresh), 1);
        assert_eq!(PyUnstable_Object_IsUniquelyReferenced(fresh), 1);
        assert_eq!(PyUnstable_Object_IsUniqueReferencedTemporary(fresh), 0);
        refcnt::incref(fresh);
        assert_eq!(PyUnstable_Object_IsUniquelyReferenced(fresh), 0);
        refcnt::decref(fresh);
        refcnt::decref(fresh);
        // A bound object is never unique, even with a C count of 1.
        let op = mirror::new_ref(rt, bound);
        assert_eq!(capi::refcnt::Py_REFCNT(op), 1);
        assert_eq!(PyUnstable_Object_IsUniquelyReferenced(op), 0);
        assert_eq!(PyUnstable_Object_IsUniqueReferencedTemporary(op), 0);
        refcnt::decref(op);
        // Immortal statics are never unique.
        assert_eq!(PyUnstable_Object_IsUniquelyReferenced(statics::none()), 0);
        assert_eq!(
            PyUnstable_Object_IsUniqueReferencedTemporary(statics::none()),
            0
        );
    }
}
