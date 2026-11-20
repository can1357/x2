//! Finalization (Phase 7, `docs/contracts/gc.md` (d)): registering objects that need work
//! when they die, and running that work for objects the collector queued.
//!
//! **Registration.** [`Rt::alloc`] registers every object whose class has
//! [`TypeFlags::HAS_FINALIZER`] (a `__del__` in its slot table), whatever its storage family,
//! so heap subclasses of `list`, `dict`, `int`, … with `__del__` are covered as well as
//! plain instances. CPython also honours a `__del__` that appears later: when a class gains
//! one ([`register_instances`], from the slot table refresh) its existing instances are
//! registered, and `__class__` assignment to such a class registers the object
//! ([`class_assigned`]). Other finalizable objects register themselves with
//! [`Rt::register_finalizer`]: memoryviews holding a Python exporter's buffer (PEP 688), and
//! the vm's generators and coroutines. Registration is idempotent.
//!
//! **Running.** The collector queues registered objects it finds dead, keeps them (and what
//! they reach) alive one more cycle, and the vm's poll service pops them after running the
//! weak-reference callbacks. It finalizes its own families (generators, coroutines) and
//! passes everything else to [`finalize`]. As in CPython (PEP 442): `__del__` runs at most
//! once per object, may resurrect it, its exceptions are reported as unraisable, `gc.garbage`
//! is never used, and the order between unrelated objects is unspecified.

use core::ptr::NonNull;

use abi::{GcHeader, OpaqueType, Value};

use crate::buffer::{self, MemoryView};
use crate::call::call_method_value;
use crate::cobject::{self, CObject};
use crate::dict::{self, Dict, DictEvent};
use crate::layout::{Gc, object_of};
use crate::names::Slot;
use crate::native;
use crate::repr::repr;
use crate::runtime::Rt;
use crate::string::Str;
use crate::typeobj::{Type, TypeFlags};

impl Rt {
    /// Asks the collector to hand `value` (a heap object) to the finalizer service once it
    /// is found dead. Idempotent; an object is finalized at most once.
    ///
    /// # Panics
    /// If `value` is not a heap object.
    pub fn register_finalizer(&mut self, value: Value) {
        let object = object_of(value).expect("only heap objects are finalized");
        self.shared.get_mut().heap.register_finalizer(object);
    }

    /// Withdraws `value` (a heap object) from finalization because its state needs no
    /// finalizer any more: a dead object is then freed by the first collection that finds it,
    /// instead of being kept, with everything it reaches, for one more cycle. For the vm's own
    /// families (generators, coroutines), whose finalizer is not a `__del__`. A class's
    /// `__del__` must still run: use [`withdraw_native_finalizer`] for native types that define
    /// one.
    ///
    /// # Panics
    /// If `value` is not a heap object.
    pub fn unregister_finalizer(&mut self, value: Value) {
        let object = object_of(value).expect("only heap objects are finalized");
        self.shared.get_mut().heap.unregister_finalizer(object);
    }
}

/// Withdraws `value` from finalization when its class's `__del__` is still `base`'s native one.
///
/// That covers an exact `base` instance or a subclass that did not override it; the caller
/// withdraws because the object's state makes that finalizer a no-op (a done `Task`, a
/// `Future` whose exception was retrieved, an awaitable already awaited, an io stream closed
/// for good). A subclass with its own `__del__` stays registered. The owner registers it
/// again ([`Rt::register_finalizer`]) if its state needs the finalizer once more.
pub fn withdraw_native_finalizer(rt: &mut Rt, value: Value, base: Gc<Type>) {
    if rt.type_of(value).slot(Slot::Del) == base.slot(Slot::Del) {
        rt.unregister_finalizer(value);
    }
}

/// Runs the finalizer of `object`, which the vm popped from the collector's queue and holds
/// in a native local. Never leaves an exception pending; call it with none pending.
///
/// If the object's class currently has `__del__`, calls it (bound as attribute access binds
/// it). An exception it raises is reported through the unraisable hook as CPython 3.14 does:
/// `Exception ignored while calling deallocator <repr(__del__)>`, with no object. A
/// memoryview releases its export, calling a Python exporter's `__release_buffer__`. Anything
/// else (for example a class whose `__del__` was deleted since) needs nothing.
pub fn finalize(rt: &mut Rt, object: NonNull<GcHeader>) {
    debug_assert!(!rt.is_pending(), "finalizer run with an exception pending");
    // SAFETY: popped objects stay allocated while the caller holds them.
    let value = unsafe { rt.box_object(object) };
    let previous = rt.enter_finalizer();
    run_finalizer(rt, value);
    rt.leave_finalizer(previous);
    // A watched dict reports its death after any `__del__`, as CPython's `dict_dealloc`.
    if let Some(dict) = Gc::<Dict>::downcast(value)
        && dict::watchers(dict) != 0
    {
        dict::notify(
            rt,
            dict,
            DictEvent::Deallocated,
            Value::UNBOUND,
            Value::UNBOUND,
        );
    }
}

/// The `__del__`, C-companion and memoryview parts of [`finalize`].
fn run_finalizer(rt: &mut Rt, value: Value) {
    let companion = Gc::<CObject>::downcast(value);
    let ty = rt.type_of(value);
    if ty.has_flags(TypeFlags::HAS_FINALIZER)
        && let Some(del) = ty.slot(Slot::Del)
    {
        if call_method_value(rt, del, value, &[], Value::NONE).is_err() {
            report_deallocator_error(rt, del);
        }
        if let Some(companion) = companion {
            cobject::finalize(rt, companion);
        }
        return;
    }
    if let Some(companion) = companion {
        cobject::finalize(rt, companion);
        return;
    }
    if native::get::<MemoryView>(&value).is_some() {
        buffer::finalize_view(rt, value);
    }
}

/// Reports the pending exception of a failed `__del__` as CPython does.
fn report_deallocator_error(rt: &mut Rt, del: Value) {
    let exception = rt.take_exception();
    let shown = if let Ok(text) = repr(rt, del) {
        Gc::<Str>::downcast(text).map_or_else(String::new, |text| text.to_string())
    } else {
        rt.clear_exception();
        String::from("<object repr() failed>")
    };
    let message = format!("Exception ignored while calling deallocator {shown}");
    rt.report_unraisable(exception, Value::NONE, &message);
}

/// Registers every existing instance of exactly `ty`, which just gained `__del__` (CPython
/// finalizes objects with the `__del__` their class has when they die).
///
/// Collects first, so instances that were already unreachable stay unfinalized, as they would be in CPython.
/// Costs a full collection and a heap walk; it runs only when an existing class gains
/// `__del__`.
pub fn register_instances(rt: &mut Rt, ty: Gc<Type>) {
    rt.collect();
    let class = ty.as_ptr().cast::<OpaqueType>();
    let mut instances = Vec::new();
    rt.heap().visit_objects(|object| {
        // SAFETY: the heap visits allocated objects, whose headers are initialised.
        if unsafe { object.as_ref() }.ty() == class {
            instances.push(object);
        }
    });
    // Registration neither allocates nor collects, so the pointers stay valid (G1).
    for object in instances {
        rt.heap_mut().register_finalizer(object);
    }
}

/// After `object.__class__ = new`: registers `object` when `new` has `__del__`.
pub fn class_assigned(rt: &mut Rt, object: Value, new: Gc<Type>) {
    if let Some(header) = object_of(object) {
        // SAFETY: this is a live instance; clearing a hint never elides finalization.
        unsafe { gc::Heap::clear_finalizer_inert(header) };
    }
    if new.has_flags(TypeFlags::HAS_FINALIZER) {
        rt.register_finalizer(object);
    }
}
