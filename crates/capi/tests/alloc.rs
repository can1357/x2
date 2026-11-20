//! Memory and object allocation (W2, `docs/contracts/capi.md` §4.6, §9-§11).
//!
//! The allocator domains and hooks, head blocks and their external-byte accounting,
//! `PyObject_Init` kinds, GC allocation and tracking, `PyType_GenericAlloc`, finalizers from
//! deallocators, `PyGC_*`, the object visitor and `PyTraceMalloc_Track`. Messages and results
//! are CPython 3.15.2's (`capi/tests/w2_alloc.c` checks them byte for byte through the harness).

use core::ffi::{c_int, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use abi::Value;
use capi::alloc::{
    _PyObject_GC_New, _PyObject_GC_NewVar, _PyObject_GC_Resize, _PyObject_New, PyGC_Collect,
    PyGC_Disable, PyGC_Enable, PyGC_IsEnabled, PyObject_CallFinalizer,
    PyObject_CallFinalizerFromDealloc, PyObject_ClearWeakRefs, PyObject_GC_Del,
    PyObject_GC_IsFinalized, PyObject_GC_IsTracked, PyObject_GC_Track, PyObject_GC_UnTrack,
    PyObject_IS_GC, PyObject_Init, PyType_GenericAlloc, PyType_GenericNew,
    PyUnstable_GC_VisitObjects,
};
use capi::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, PYMEM_DOMAIN_MEM, PYMEM_DOMAIN_OBJ, PYMEM_DOMAIN_RAW,
    Py_TPFLAGS_HAVE_GC, PyMemAllocatorEx, PyObject, PyTypeObject, PyVarObject,
};
use capi::mem::{
    PyMem_Calloc, PyMem_Free, PyMem_GetAllocator, PyMem_Malloc, PyMem_RawCalloc, PyMem_RawFree,
    PyMem_RawMalloc, PyMem_RawRealloc, PyMem_Realloc, PyMem_SetAllocator, PyObject_Calloc,
    PyObject_Free, PyObject_Malloc, PyObject_Realloc,
};
use capi::mirror::{self, MirrorFlags, MirrorKind};
use capi::refcnt;
use capi::tracemalloc::{PyTraceMalloc_Track, PyTraceMalloc_Untrack};
use objects::string;
use objects::typeops::{self, ForeignTypeSpec};
use objects::{BuiltinType, CObject, Exc, Gc, InstanceLayout, Rt, TypeFlags, cobject, dict};
use vm::{Interpreter, VmConfig};

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

/// A deterministic interpreter bound to the C API.
fn interpreter() -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig {
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    })
    .expect("interpreter starts");
    capi::init(interp.main_context_mut()).expect("the C API binds");
    interp
}

/// Deallocations run by [`thing_dealloc`].
static DEALLOCS: AtomicUsize = AtomicUsize::new(0);
/// Finalizer runs of [`thing_finalize`].
static FINALIZES: AtomicUsize = AtomicUsize::new(0);
/// A reference [`thing_finalize`] stores to resurrect its object (address, 0 when none).
static RESURRECT: AtomicUsize = AtomicUsize::new(0);

/// `tp_finalize`: counts; resurrects the object when asked through [`RESURRECT`].
unsafe extern "C" fn thing_finalize(op: *mut PyObject) {
    FINALIZES.fetch_add(1, Ordering::SeqCst);
    if RESURRECT.load(Ordering::SeqCst) == 1 {
        RESURRECT.store(op.addr(), Ordering::SeqCst);
        // SAFETY: a live object inside its finalizer.
        unsafe { refcnt::incref(op) };
    }
}

/// `tp_dealloc`: the CPython pattern (finalizer, untrack, free).
unsafe extern "C" fn thing_dealloc(op: *mut PyObject) {
    // SAFETY: called with a dying object on the interpreter thread.
    unsafe {
        if PyObject_CallFinalizerFromDealloc(op) < 0 {
            return;
        }
        DEALLOCS.fetch_add(1, Ordering::SeqCst);
        PyObject_GC_UnTrack(op.cast());
        PyObject_GC_Del(op.cast());
    }
}

/// A statically allocated GC extension type over `object` with a 32-byte instance.
static mut THING: PyTypeObject = PyTypeObject {
    ob_base: PyVarObject {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: null_mut(),
        },
        ob_size: 0,
    },
    tp_name: c"w2.Thing".as_ptr(),
    tp_basicsize: 32,
    tp_itemsize: 8,
    tp_flags: Py_TPFLAGS_HAVE_GC,
    tp_dealloc: Some(thing_dealloc),
    tp_finalize: Some(thing_finalize),
    tp_alloc: Some(PyType_GenericAlloc),
    ..PyTypeObject::ZERO
};

/// Binds [`THING`] to a fresh x2 type (what `PyType_Ready` does).
fn bind_thing(rt: &mut Rt) -> *mut PyTypeObject {
    let namespace = dict::new(rt).expect("dict");
    let namespace = Gc::<dict::Dict>::downcast(namespace).expect("a dict");
    let name = string::from_str(rt, "w2.Thing").expect("str");
    let qualname = string::from_str(rt, "Thing").expect("str");
    let module = string::from_str(rt, "w2").expect("str");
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
        THING.tp_cache = ty.as_ptr().cast();
    }
    &raw mut THING
}

/// The flags of a headed object.
unsafe fn flags(op: *mut PyObject) -> u16 {
    // SAFETY: a headed object (caller contract).
    unsafe { (*mirror::head(op)).flags }
}

#[test]
fn every_domain_hands_out_distinct_blocks_and_rejects_oversize_requests() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let _vm = interpreter();
    type Family = (
        unsafe extern "C" fn(usize) -> *mut c_void,
        unsafe extern "C" fn(usize, usize) -> *mut c_void,
        unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void,
        unsafe extern "C" fn(*mut c_void),
    );
    let families: [Family; 3] = [
        (
            PyMem_RawMalloc,
            PyMem_RawCalloc,
            PyMem_RawRealloc,
            PyMem_RawFree,
        ),
        (PyMem_Malloc, PyMem_Calloc, PyMem_Realloc, PyMem_Free),
        (
            PyObject_Malloc,
            PyObject_Calloc,
            PyObject_Realloc,
            PyObject_Free,
        ),
    ];
    for (malloc, calloc, realloc, free) in families {
        // SAFETY: the C API is bound to this interpreter on this thread; every block is used
        // within its size and freed by its own family.
        unsafe {
            let (a, b, c) = (malloc(0), malloc(0), calloc(0, 0));
            assert!(!a.is_null() && !b.is_null() && !c.is_null());
            assert_ne!(a, b);
            assert_eq!(a.addr() % 16, 0);
            free(a);
            free(b);
            free(c);
            let z = calloc(10, 10).cast::<u8>();
            assert!((0..100).all(|i| *z.add(i) == 0));
            z.write_bytes(0xAB, 100);
            let grown = realloc(z.cast(), 5000).cast::<u8>();
            assert!(!grown.is_null());
            assert_eq!((*grown, *grown.add(99)), (0xAB, 0xAB));
            free(grown.cast());
            assert!(malloc(isize::MAX as usize + 1).is_null());
            assert!(calloc(2, isize::MAX as usize).is_null());
            let kept = malloc(8);
            assert!(realloc(kept, isize::MAX as usize + 1).is_null());
            free(kept);
            free(null_mut());
        }
    }
}

/// Calls counted by [`counting_malloc`] and [`counting_free`].
static HOOK_MALLOCS: AtomicUsize = AtomicUsize::new(0);
static HOOK_FREES: AtomicUsize = AtomicUsize::new(0);
/// The allocator the counting hook wraps.
static mut WRAPPED: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: null_mut(),
    malloc: None,
    calloc: None,
    realloc: None,
    free: None,
};

unsafe extern "C" fn counting_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
    HOOK_MALLOCS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the wrapped allocator was copied from the domain before the hook went in.
    unsafe {
        let wrapped = WRAPPED;
        wrapped.malloc.expect("malloc")(wrapped.ctx, size)
    }
}

unsafe extern "C" fn counting_free(_ctx: *mut c_void, ptr: *mut c_void) {
    HOOK_FREES.fetch_add(1, Ordering::SeqCst);
    // SAFETY: as above.
    unsafe {
        let wrapped = WRAPPED;
        wrapped.free.expect("free")(wrapped.ctx, ptr);
    }
}

#[test]
fn allocator_hooks_wrap_each_domain() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let _vm = interpreter();
    for domain in [PYMEM_DOMAIN_RAW, PYMEM_DOMAIN_MEM, PYMEM_DOMAIN_OBJ] {
        // SAFETY: the C API is bound; the hook wraps the domain's allocator and is removed
        // before any block it saw outlives it.
        unsafe {
            let mut previous = PyMemAllocatorEx {
                ctx: null_mut(),
                malloc: None,
                calloc: None,
                realloc: None,
                free: None,
            };
            PyMem_GetAllocator(domain, &raw mut previous);
            assert!(previous.malloc.is_some());
            WRAPPED = previous;
            let mut hook = PyMemAllocatorEx {
                ctx: null_mut(),
                malloc: Some(counting_malloc),
                calloc: previous.calloc,
                realloc: previous.realloc,
                free: Some(counting_free),
            };
            PyMem_SetAllocator(domain, &raw mut hook);
            HOOK_MALLOCS.store(0, Ordering::SeqCst);
            HOOK_FREES.store(0, Ordering::SeqCst);
            let (malloc, free): (
                unsafe extern "C" fn(usize) -> *mut c_void,
                unsafe extern "C" fn(*mut c_void),
            ) = match domain {
                PYMEM_DOMAIN_RAW => (PyMem_RawMalloc, PyMem_RawFree),
                PYMEM_DOMAIN_MEM => (PyMem_Malloc, PyMem_Free),
                _ => (PyObject_Malloc, PyObject_Free),
            };
            free(malloc(24));
            assert_eq!(HOOK_MALLOCS.load(Ordering::SeqCst), 1);
            assert_eq!(HOOK_FREES.load(Ordering::SeqCst), 1);
            PyMem_SetAllocator(domain, &raw mut previous);
        }
    }
    let mut unknown = PyMemAllocatorEx {
        ctx: core::ptr::dangling_mut::<c_void>(),
        malloc: Some(counting_malloc),
        calloc: None,
        realloc: None,
        free: None,
    };
    // SAFETY: writable storage.
    unsafe { PyMem_GetAllocator(7, &raw mut unknown) };
    assert!(unknown.ctx.is_null() && unknown.malloc.is_none() && unknown.free.is_none());
}

#[test]
fn object_blocks_count_as_external_heap_memory() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let before = vm.rt.heap().stats().external_bytes;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let block = PyObject_Malloc(1 << 20);
        assert!(!block.is_null());
        assert!(vm.rt.heap().stats().external_bytes >= before + (1 << 20));
        let moved = PyObject_Realloc(block, 4 << 20);
        assert!(vm.rt.heap().stats().external_bytes >= before + (4 << 20));
        PyObject_Free(moved);
    }
    assert_eq!(vm.rt.heap().stats().external_bytes, before);
    // SAFETY: as above; the address is only a key.
    unsafe {
        let key = 0x1000_usize;
        assert_eq!(PyTraceMalloc_Track(5, key, 1 << 20), -2);
        assert_eq!(vm.rt.heap().stats().external_bytes, before + (1 << 20));
        assert_eq!(PyTraceMalloc_Track(5, key, 2 << 20), -2);
        assert_eq!(vm.rt.heap().stats().external_bytes, before + (2 << 20));
        assert_eq!(PyTraceMalloc_Untrack(5, key), -2);
        assert_eq!(PyTraceMalloc_Untrack(5, key), -2);
    }
    assert_eq!(vm.rt.heap().stats().external_bytes, before);
    vm::tracemalloc::start(&mut vm.rt, 1);
    // SAFETY: as above.
    unsafe {
        let key = 0x2000_usize;
        assert_eq!(PyTraceMalloc_Track(5, key, 1000), 0);
        assert!(
            vm::tracemalloc::traces()
                .iter()
                .any(|&(domain, size, _)| domain == 5 && size == 1000)
        );
        assert_eq!(PyTraceMalloc_Untrack(5, key), 0);
        assert!(
            !vm::tracemalloc::traces()
                .iter()
                .any(|&(domain, _, _)| domain == 5)
        );
    }
    vm::tracemalloc::stop(&mut vm.rt);
    assert_eq!(vm.rt.heap().stats().external_bytes, before);
}

#[test]
fn init_makes_native_objects_and_foreign_memory_immortal() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let tp = bind_thing(&mut vm.rt);
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = PyObject_Init(PyObject_Malloc(32).cast(), tp);
        assert_eq!(refcnt::count(op), 1);
        assert_eq!((*op).ob_type, tp);
        let head = mirror::head(op);
        assert_eq!((*head).kind, MirrorKind::Native);
        assert_ne!(flags(op) & MirrorFlags::NATIVE, 0);
        assert_eq!(PyObject_GC_IsTracked(op), 0);
        let companion = mirror::value(&mut vm.rt, op).expect("companion");
        let object = Gc::<CObject>::downcast(companion).expect("a companion");
        assert_eq!(object.block(), op.addr());
        // A bound object that moves is rebound and its companion follows.
        let moved = _PyObject_GC_Resize(op.cast(), 40).cast::<PyObject>();
        assert!(!moved.is_null());
        assert_eq!(object.block(), moved.addr());
        assert_eq!(mirror::lookup(companion), Some(moved));
        assert_eq!((*moved.cast::<PyVarObject>()).ob_size, 40);
        refcnt::decref(moved);

        let null = PyObject_Init(null_mut(), tp);
        assert!(null.is_null());
        assert!(vm.rt.pending_matches(Exc::MemoryError));
        vm.rt.clear_exception();

        let mut foreign = [0_u64; 8];
        let op = foreign.as_mut_ptr().add(2).cast::<PyObject>();
        assert_eq!(PyObject_Init(op, tp), op);
        assert!(!mirror::has_head(op));
        assert!(refcnt::is_immortal(op));
    }
}

#[test]
fn gc_objects_track_once_and_negative_sizes_are_bad_calls() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let tp = bind_thing(&mut vm.rt);
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = _PyObject_GC_New(tp);
        assert_eq!(PyObject_IS_GC(op), 1);
        assert_eq!(PyObject_GC_IsTracked(op), 0);
        PyObject_GC_Track(op.cast());
        assert_eq!(PyObject_GC_IsTracked(op), 1);
        PyObject_GC_UnTrack(op.cast());
        PyObject_GC_UnTrack(op.cast());
        assert_eq!(PyObject_GC_IsTracked(op), 0);
        assert_eq!(PyObject_GC_IsFinalized(op), 0);
        PyObject_GC_Del(op.cast());

        assert!(_PyObject_GC_NewVar(tp, -1).is_null());
        let exception = vm.rt.take_exception();
        assert_eq!(vm.rt.type_name(exception).to_string(), "SystemError");
        let message = objects::repr::to_str(&mut vm.rt, exception).expect("str");
        assert_eq!(
            Gc::<string::Str>::downcast(message)
                .expect("a str")
                .to_string(),
            "Python/gc.c:2056: bad argument to internal function"
        );

        let plain = _PyObject_New(tp);
        PyObject_ClearWeakRefs(plain);
        assert!(vm.rt.pending_matches(Exc::SystemError));
        vm.rt.clear_exception();
        PyObject_Free(plain.cast());
    }
}

#[test]
fn generic_alloc_zeroes_tracks_and_finalizes_once() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let tp = bind_thing(&mut vm.rt);
    DEALLOCS.store(0, Ordering::SeqCst);
    FINALIZES.store(0, Ordering::SeqCst);
    RESURRECT.store(0, Ordering::SeqCst);
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = PyType_GenericNew(tp, null_mut(), null_mut());
        assert!(!op.is_null());
        assert_eq!((*op.cast::<PyVarObject>()).ob_size, 0);
        assert!((16..40).all(|i| *op.cast::<u8>().add(i) == 0));
        assert_eq!(PyObject_GC_IsTracked(op), 1);
        PyObject_CallFinalizer(op);
        PyObject_CallFinalizer(op);
        assert_eq!(FINALIZES.load(Ordering::SeqCst), 1);
        assert_eq!(PyObject_GC_IsFinalized(op), 1);
        refcnt::decref(op);
        assert_eq!(FINALIZES.load(Ordering::SeqCst), 1);
        assert_eq!(DEALLOCS.load(Ordering::SeqCst), 1);

        // A finalizer that resurrects its object stops the deallocator.
        RESURRECT.store(1, Ordering::SeqCst);
        let op = PyType_GenericAlloc(tp, 3);
        assert_eq!((*op.cast::<PyVarObject>()).ob_size, 3);
        refcnt::decref(op);
        assert_eq!(FINALIZES.load(Ordering::SeqCst), 2);
        assert_eq!(DEALLOCS.load(Ordering::SeqCst), 1);
        assert_eq!(RESURRECT.load(Ordering::SeqCst), op.addr());
        assert_eq!(refcnt::count(op), 1);
        assert_eq!(flags(op) & MirrorFlags::DEALLOC, 0);
        RESURRECT.store(0, Ordering::SeqCst);
        refcnt::decref(op);
        assert_eq!(FINALIZES.load(Ordering::SeqCst), 2);
        assert_eq!(DEALLOCS.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn collector_switches_and_collect_keeps_the_pending_exception() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        assert_eq!(PyGC_IsEnabled(), 1);
        assert_eq!(PyGC_Disable(), 1);
        assert_eq!(PyGC_Disable(), 0);
        assert_eq!(PyGC_Collect(), 0);
        assert_eq!(PyGC_Enable(), 0);
        assert_eq!(PyGC_Enable(), 1);
        let _ = vm.rt.raise(Exc::KeyError, "kept");
        assert!(PyGC_Collect() >= 0);
        assert!(vm.rt.pending_matches(Exc::KeyError));
        vm.rt.clear_exception();
    }
}

/// Objects seen by [`count_lists`] and the count at which it stops.
static VISITED: AtomicUsize = AtomicUsize::new(0);
static VISIT_LIMIT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn count_lists(op: *mut PyObject, _arg: *mut c_void) -> c_int {
    // SAFETY: the visitor receives a valid object reference.
    let rt = unsafe { capi::rt() };
    // SAFETY: as above.
    let value = unsafe { mirror::value(rt, op) }.expect("value");
    if rt.is_exact(value, BuiltinType::List) {
        let seen = VISITED.fetch_add(1, Ordering::SeqCst) + 1;
        return c_int::from(seen < VISIT_LIMIT.load(Ordering::SeqCst));
    }
    1
}

#[test]
fn visit_objects_stops_when_the_callback_returns_zero() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let lists: Vec<Value> = (0..3)
        .map(|_| objects::list::from_slice(&mut vm.rt, &[]).expect("list"))
        .collect();
    let mut roots = abi::RootRange::new(lists.as_ptr(), lists.len());
    // SAFETY: `lists` stays in place until unlinked.
    unsafe { vm.rt.thread_mut().link_roots(&raw mut roots) };
    VISITED.store(0, Ordering::SeqCst);
    VISIT_LIMIT.store(2, Ordering::SeqCst);
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe { PyUnstable_GC_VisitObjects(Some(count_lists), null_mut()) };
    assert_eq!(VISITED.load(Ordering::SeqCst), 2);
    assert!(vm.rt.heap().automatic_collection());
    // SAFETY: linked above.
    unsafe { vm.rt.thread_mut().unlink_roots(&raw mut roots) };
}
