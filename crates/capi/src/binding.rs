//! The C API's per-interpreter bindings and the C API lock (ADR 0113).
//!
//! Every interpreter that loads an extension gets a [`Binding`]: its `CapiState`, the runtime
//! area's state and its copies of the *regions*, statically allocated C memory whose contents
//! belong to one interpreter (the static type objects, the `PyExc_*` pointers, the `datetime`
//! C API table). Binding an interpreter joins its GIL to the C API lock
//! (`vm::gil::Gil::join`), so the interpreters that use the C API run one at a time. Whenever a
//! thread of another binding takes the lock, [`on_take`] switches: it saves the regions into
//! the binding that ran last, copies the new binding's contents (or the pristine ones) into
//! place and publishes the new binding's globals.

use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, Ordering};
use std::hash::BuildHasherDefault;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use vm::VmThread;
use vm::gil::Gil;

use crate::CapiState;
use crate::ffi::PyTypeObject;
use crate::mirror::AddrMap;
use crate::runtime::RuntimeState;

/// One interpreter's binding of the C API.
pub(crate) struct Binding {
    /// Unique in the process, never reused (the key of its `GilShared` values).
    pub(crate) id: u64,
    /// The interpreter.
    pub(crate) vm: *mut VmThread,
    /// Whether it is a main interpreter.
    pub(crate) main: bool,
    /// Its C API state (from `Box::into_raw`, freed by `lib.rs`'s teardown).
    pub(crate) state: *mut CapiState,
    /// The runtime area's state, null before `runtime::init` and after its teardown.
    pub(crate) runtime: *mut RuntimeState,
    /// The contents of each region (by index) while another binding is active; `None` or
    /// missing: the pristine contents.
    saved: Vec<Option<Box<[u8]>>>,
}

/// Statically allocated C memory with per-interpreter contents.
struct Region {
    /// Its address.
    addr: usize,
    /// Its contents before any interpreter wrote it.
    pristine: Box<[u8]>,
    /// Whether it is a static `PyTypeObject` (its record is dropped when a binding ends).
    is_type: bool,
}

/// The bindings and regions of the process.
struct Registry {
    /// Live bindings in creation order.
    bindings: Vec<*mut Binding>,
    /// Registered regions.
    regions: Vec<Region>,
    /// Region index by address.
    index: AddrMap<usize>,
    /// The id the next binding gets.
    next_id: u64,
    /// The C API lock, made by the first binding.
    lock: Option<Arc<Gil>>,
}

// SAFETY: the raw binding pointers are only dereferenced by the holder of the C API lock (or,
// for the immutable fields, while the registry keeps the binding alive); the registry mutex
// orders every access to the vectors.
unsafe impl Send for Registry {}

/// The registry; held only for bookkeeping and the copies of a switch, never across a wait.
static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    bindings: Vec::new(),
    regions: Vec::new(),
    index: AddrMap::with_hasher(BuildHasherDefault::new()),
    next_id: 1,
    lock: None,
});

/// The binding whose contents are in place (the one whose thread holds the C API lock, or the
/// one that held it last), or null.
static ACTIVE: AtomicPtr<Binding> = AtomicPtr::new(null_mut());

/// The registry, also after a thread panicked while holding it.
fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The active binding, or null.
pub(crate) fn active() -> *mut Binding {
    ACTIVE.load(Ordering::Acquire)
}

/// Binds `vm` (not bound yet, its GIL held by the caller): registers a binding with `state`
/// and makes it active. The C API lock exists from the second binding of the process on: the
/// binding that makes it joins the GIL of the one bound before (the only one) and then its
/// own; later bindings join their own. A process that binds one interpreter never has the
/// lock. Returns whether it is the first binding of the process.
pub(crate) fn create(vm: &mut VmThread, state: *mut CapiState) -> bool {
    let main = vm::interpreters::is_main(vm);
    let vm_ptr = ptr::from_mut(vm);
    let me = vm.threads().active();
    let (binding, lock, first, earlier) = {
        let mut registry = registry();
        let first = registry.bindings.is_empty();
        // The second binding makes the lock, held by this thread until the earlier binding's
        // GIL is joined: bindings made meanwhile wait for it.
        let earlier = if registry.lock.is_none() {
            registry.bindings.first().map(|&earlier| {
                // SAFETY: a registered binding is live, and so is its interpreter.
                let gil = Arc::clone(unsafe { (*(*earlier).vm).gil() });
                (gil, earlier.expose_provenance())
            })
        } else {
            None
        };
        if earlier.is_some() {
            registry.lock = Some(Arc::new(Gil::new(me)));
        }
        let id = registry.next_id;
        registry.next_id += 1;
        let binding = Box::into_raw(Box::new(Binding {
            id,
            vm: vm_ptr,
            main,
            state,
            runtime: null_mut(),
            saved: Vec::new(),
        }));
        registry.bindings.push(binding);
        (binding, registry.lock.clone(), first, earlier)
    };
    let token = binding.expose_provenance();
    let Some(lock) = lock else {
        // SAFETY: the only binding: nothing else runs C code.
        unsafe { on_take(token) };
        return first;
    };
    // The earlier binding's threads do not take the lock before the join, and this thread
    // waits for nothing else they hold. An earlier interpreter whose GIL finalizes has run its
    // last C code (its teardown hooks precede `Gil::retire`): the lock stays held here.
    let still_held = earlier.is_some_and(|(gil, earlier_token)| {
        !gil.join_from(Arc::clone(&lock), earlier_token, on_take, me)
    });
    if !still_held {
        lock.take(me);
    }
    // SAFETY: the calling thread holds the C API lock and the binding is registered.
    unsafe { on_take(token) };
    vm.gil().join(lock, token, on_take);
    first
}

/// The joined-lock hook ([`Gil::join`]): makes the binding `token` active on the thread that
/// just took the C API lock.
///
/// # Safety
/// `token` is a live binding's exposed address; the caller holds the C API lock.
unsafe fn on_take(token: usize) {
    let to = ptr::with_exposed_provenance_mut::<Binding>(token);
    let from = ACTIVE.load(Ordering::Acquire);
    if from != to {
        // SAFETY: caller contract; `from` is null or a live binding (a binding leaves the
        // active slot before it is freed).
        unsafe { switch(from, to) };
    }
    // SAFETY: caller contract.
    crate::runtime::sync_thread(unsafe { (*to).id });
}

/// Saves the regions into `from` (when non-null), puts `to`'s contents in place (null: the
/// pristine contents) and publishes `to`'s globals.
///
/// # Safety
/// The caller holds the C API lock; `from` and `to` are null or live bindings.
unsafe fn switch(from: *mut Binding, to: *mut Binding) {
    let registry = registry();
    for (index, region) in registry.regions.iter().enumerate() {
        let len = region.pristine.len();
        let place = ptr::with_exposed_provenance_mut::<u8>(region.addr);
        // SAFETY: a region is registered C memory of `len` bytes that only the holder of the
        // C API lock reads or writes; the bindings are live (caller contract).
        unsafe {
            if !from.is_null() {
                let saved = &mut (*from).saved;
                if saved.len() <= index {
                    saved.resize_with(index + 1, || None);
                }
                let copy = saved[index]
                    .get_or_insert_with(|| vec![0; len].into_boxed_slice());
                ptr::copy_nonoverlapping(place, copy.as_mut_ptr(), len);
            }
            let source = if to.is_null() {
                &region.pristine
            } else {
                (&(*to).saved)
                    .get(index)
                    .and_then(Option::as_ref)
                    .unwrap_or(&region.pristine)
            };
            ptr::copy_nonoverlapping(source.as_ptr(), place, len);
        }
    }
    drop(registry);
    publish(to);
}

/// Publishes the globals of `to` (null: none).
fn publish(to: *mut Binding) {
    ACTIVE.store(to, Ordering::Release);
    if to.is_null() {
        crate::publish(null_mut(), null_mut(), 0);
        crate::runtime::publish(null_mut());
    } else {
        // SAFETY: a live binding (caller contract of `switch`).
        let binding = unsafe { &*to };
        crate::publish(binding.state, binding.vm, binding.id);
        crate::runtime::publish(binding.runtime);
    }
}

/// Registers `len` bytes at `addr` as a region (once; later calls do nothing), capturing its
/// current contents as the pristine ones. Code that writes per-interpreter contents into
/// static memory registers it before its first write.
///
/// # Safety
/// `addr` is statically allocated memory of `len` bytes, written only by the holder of the
/// C API lock.
pub(crate) unsafe fn region(addr: *mut u8, len: usize, is_type: bool) {
    let mut registry = registry();
    let key = addr.expose_provenance();
    if registry.index.contains_key(&key) {
        return;
    }
    // SAFETY: caller contract.
    let pristine = unsafe { core::slice::from_raw_parts(addr, len) }.into();
    let index = registry.regions.len();
    registry.regions.push(Region {
        addr: key,
        pristine,
        is_type,
    });
    registry.index.insert(key, index);
}

/// Registers the static type object `tp` as a region ([`region`]).
///
/// # Safety
/// `tp` is a statically allocated type object.
pub(crate) unsafe fn static_type(tp: *mut PyTypeObject) {
    // SAFETY: forwarded caller contract.
    unsafe { region(tp.cast(), size_of::<PyTypeObject>(), true) };
}

/// Records the runtime area's state of the active binding (null at its teardown).
pub(crate) fn set_runtime(runtime: *mut RuntimeState) {
    let binding = active();
    if !binding.is_null() {
        // The registry orders this write with the readers of other threads.
        let _registry = registry();
        // SAFETY: the active binding is live; only the holder of the C API lock writes it.
        unsafe { (*binding).runtime = runtime };
    }
}

/// The number of live bindings.
pub(crate) fn count() -> usize {
    registry().bindings.len()
}

/// The runtime states of the live bindings in CPython's interpreter list order
/// (`PyInterpreterState_Head`/`Next`): the newest subinterpreter first, the main interpreter
/// last.
pub(crate) fn runtimes() -> Vec<*mut RuntimeState> {
    let registry = registry();
    let mut ordered: Vec<*mut Binding> = registry.bindings.iter().rev().copied().collect();
    // SAFETY: registered bindings are live.
    ordered.sort_by_key(|&binding| unsafe { (*binding).main });
    ordered
        .into_iter()
        // SAFETY: as above.
        .map(|binding| unsafe { (*binding).runtime })
        .filter(|runtime| !runtime.is_null())
        .collect()
}

/// The runtime state of the binding `id`, if it is live and has one.
pub(crate) fn runtime_of(id: u64) -> Option<*mut RuntimeState> {
    registry()
        .bindings
        .iter()
        // SAFETY: registered bindings are live.
        .map(|&binding| unsafe { &*binding })
        .find(|binding| binding.id == id)
        .map(|binding| binding.runtime)
        .filter(|runtime| !runtime.is_null())
}

/// Ends the active binding, which is `vm`'s (its last teardown step, with its GIL and the C
/// API lock held): a subinterpreter's static type records are dropped and the pristine
/// contents put back (a main interpreter's are left in place, as at CPython's exit); the
/// binding leaves the registry and the lock.
pub(crate) fn destroy(vm: &VmThread) {
    let binding = active();
    if binding.is_null() {
        return;
    }
    // SAFETY: the active binding is live; this thread holds the C API lock.
    let (id, main) = unsafe { ((*binding).id, (*binding).main) };
    if !main {
        let types: Vec<usize> = registry()
            .regions
            .iter()
            .filter(|region| region.is_type)
            .map(|region| region.addr)
            .collect();
        for addr in types {
            // SAFETY: a registered static type object holding this binding's contents.
            unsafe { crate::types::drop_record(ptr::with_exposed_provenance_mut(addr)) };
        }
        // SAFETY: this thread holds the C API lock; the binding's contents are dropped.
        unsafe { switch(null_mut(), null_mut()) };
    }
    publish(null_mut());
    registry().bindings.retain(|&live| live != binding);
    crate::forget_shared(id);
    if let Some(lock) = vm.gil().leave() {
        lock.release(vm.threads().active(), false);
    }
    // SAFETY: made by `Box::into_raw` in `create`; it left the registry and the active slot.
    drop(unsafe { Box::from_raw(binding) });
}

/// The child of `fork()`, after `vm` replaced its GIL with a fresh one held by the forking
/// thread, the only thread left: the runtime area of `vm`'s binding uses the new GIL, and when
/// the C API lock exists, a thread that vanished may have held its mutex, so the bound
/// interpreters' GILs join a fresh lock, held by the forking thread when `vm` is bound (it held
/// the old one then, and its binding is the active one) and free otherwise.
pub(crate) fn after_fork_child(vm: &VmThread) {
    let me = vm.threads().active();
    let vm_ptr = ptr::from_ref(vm).cast_mut();
    let mut registry = registry();
    let own = registry
        .bindings
        .iter()
        .copied()
        // SAFETY: registered bindings are live.
        .find(|&binding| unsafe { (*binding).vm } == vm_ptr);
    if let Some(binding) = own {
        // SAFETY: as above; the child has one thread.
        let runtime = unsafe { (*binding).runtime };
        if !runtime.is_null() {
            // SAFETY: a live runtime state of `vm`'s binding.
            unsafe { crate::runtime::after_fork_gil(runtime, vm.gil()) };
        }
    }
    if registry.lock.is_none() {
        return;
    }
    let lock = Arc::new(if own.is_some() {
        Gil::new(me)
    } else {
        Gil::unlocked()
    });
    registry.lock = Some(Arc::clone(&lock));
    let bindings = registry.bindings.clone();
    drop(registry);
    for binding in bindings {
        // SAFETY: registered bindings are live; their interpreters outlive them. No thread
        // but this one exists in the child, so no other thread reads the joins replaced here.
        let target = unsafe { &*(*binding).vm };
        target
            .gil()
            .join(Arc::clone(&lock), binding.expose_provenance(), on_take);
    }
}
