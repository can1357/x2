//! Companions of C extension instances: the x2 side of an object whose storage is a C block.
//!
//! An instance of a type defined by a C extension over `object` lives in a block the C API
//! allocates outside the heap (`PyObject` header plus `tp_basicsize` bytes). Once the block
//! crosses into Python it gets one companion object of family [`ObjKind::CObject`] that holds
//! the block's address, carries the trailing fields of Python subclasses (`__dict__`,
//! `__slots__` members) and gives the instance its identity. The references inside the block
//! are reference-counted by the C API (`docs/contracts/capi.md` §9); the companion's trace
//! reports them through the C API's hook ([`set_trace_hook`], the block's `tp_traverse`), so
//! reference cycles through C objects are collected (ADR 0051). A companion whose type has a finalizer (`__del__`, a C
//! `tp_finalize`) is registered for finalization like any such instance, and so is one whose
//! type is a Python class (the C API registers it, so the class outlives the C deallocator);
//! the collector hands it to the C API hook ([`crate::runtime::CapiHooks::finalize`]) when it
//! becomes unreachable. The C API's binding sweep deallocates the block of every other dead
//! companion.

use core::cell::Cell;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};

use abi::{GcHeader, ObjKind};
use gc::Tracer;

use crate::{Gc, HeapObject, InstanceLayout, PyResult, Rt, Type};

/// The companion of a C extension instance: the address of its C block (0 once released).
#[repr(C)]
pub struct CObject {
    header: GcHeader,
    block: Cell<usize>,
}

/// Reports the heap references of the C block at `block` (a live `PyObject*`) to `tracer`.
/// Runs inside the collector: it must not allocate on the heap, collect or run Python.
pub type TraceBlock = unsafe fn(block: usize, tracer: &mut Tracer);

/// The C API's [`TraceBlock`], or null while no C API is bound.
static TRACE_HOOK: AtomicPtr<()> = AtomicPtr::new(null_mut());

/// Installs (or, with `None`, removes) the C API's tracer of companion blocks.
pub fn set_trace_hook(hook: Option<TraceBlock>) {
    TRACE_HOOK.store(
        hook.map_or(null_mut(), |hook| hook as *mut ()),
        Ordering::Relaxed,
    );
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (no block); the block lives
// outside the heap and its references are reported by the C API's hook, which only reports
// live heap values; `size` is `size_of::<Self>()`, the size every allocation uses.
unsafe impl HeapObject for CObject {
    const KIND: ObjKind = ObjKind::CObject;
    const PARALLEL_TRACE: bool = false;

    fn trace(&self, tracer: &mut Tracer) {
        let block = self.block.get();
        let hook = TRACE_HOOK.load(Ordering::Relaxed);
        if block != 0 && !hook.is_null() {
            // SAFETY: only `set_trace_hook` stores into `TRACE_HOOK`, always a `TraceBlock`.
            let hook = unsafe { core::mem::transmute::<*mut (), TraceBlock>(hook) };
            // SAFETY: a nonzero block is the live C object this companion owns.
            unsafe { hook(block, tracer) };
        }
    }
}

impl CObject {
    /// The address of the C block (`PyObject*`), or 0 after the C object was deallocated.
    #[inline]
    pub const fn block(&self) -> usize {
        self.block.get()
    }

    /// Replaces the block address (0 when the C API releases the block).
    #[inline]
    pub fn set_block(&self, block: usize) {
        self.block.set(block);
    }
}

/// Registers the `CObject` family with the collector unless it is registered already.
pub fn register(rt: &mut Rt) {
    if rt.shared.get().content_sizes[ObjKind::CObject as usize].is_none() {
        rt.register_kind::<CObject>();
    }
}

/// C size of a bare object (`sizeof(PyObject)`): a `CObject` type of this size adds no
/// fields to `object`.
pub const BARE_SIZE: u32 = 16;

/// The instance layout of a C type over `object`: `basic_size` is the C `tp_basicsize`,
/// which decides layout compatibility as CPython's `solid_base` does.
pub const fn layout(fields: u16, dict_field: u16, basic_size: u32) -> InstanceLayout {
    InstanceLayout {
        kind: Some(ObjKind::CObject),
        fields,
        dict_field,
        basic_size,
    }
}

/// Allocates the companion of the C block at `block` with Python type `ty` (registered for
/// finalization when `ty` has a finalizer, as every allocation is). May collect.
pub fn alloc(rt: &mut Rt, ty: Gc<Type>, block: usize) -> PyResult<Gc<CObject>> {
    let object = rt.alloc::<CObject>(ty, size_of::<CObject>())?;
    object.block.set(block);
    Ok(object)
}

/// Hands a value popped from the finalizer queue (a companion, or a value the C API
/// registered) to the C API ([`crate::finalize`]).
pub(crate) fn finalize(rt: &mut Rt, value: abi::Value) {
    if let Some(hooks) = rt.capi_hooks() {
        (hooks.finalize)(rt, value);
    }
}
