//! Companions of C extension instances: the x2 side of an object whose storage is a C block.
//!
//! An instance of a type defined by a C extension over `object` lives in a block the C API
//! allocates outside the heap (`PyObject` header plus `tp_basicsize` bytes). Once the block
//! crosses into Python it gets one companion object of family [`ObjKind::CObject`] that holds
//! the block's address, carries the trailing fields of Python subclasses (`__dict__`,
//! `__slots__` members) and gives the instance its identity. The companion traces nothing:
//! the references inside the block are reference-counted by the C API
//! (`docs/contracts/capi.md` §9). Every companion is registered for finalization, so the
//! collector hands it to the C API hook ([`crate::runtime::CapiHooks::finalize`]) when it
//! becomes unreachable, which then runs the C deallocator.

use core::cell::Cell;

use abi::{GcHeader, ObjKind};

use crate::{Gc, HeapObject, InstanceLayout, PyResult, Rt, Type};

/// The companion of a C extension instance: the address of its C block (0 once released).
#[repr(C)]
pub struct CObject {
    header: GcHeader,
    block: Cell<usize>,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (no block); there are no heap
// references to report (the block lives outside the heap and its references are counted);
// `size` is `size_of::<Self>()`, the size every allocation uses.
unsafe impl HeapObject for CObject {
    const KIND: ObjKind = ObjKind::CObject;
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
    if rt.content_sizes[ObjKind::CObject as usize].is_none() {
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

/// Allocates the companion of the C block at `block` with Python type `ty` and registers it
/// for finalization. May collect.
pub fn alloc(rt: &mut Rt, ty: Gc<Type>, block: usize) -> PyResult<Gc<CObject>> {
    let object = rt.alloc::<CObject>(ty, size_of::<CObject>())?;
    object.block.set(block);
    rt.heap_mut().register_finalizer(object.header_ptr());
    Ok(object)
}

/// Hands a companion popped from the finalizer queue to the C API ([`crate::finalize`]).
pub(crate) fn finalize(rt: &mut Rt, object: Gc<CObject>) {
    if let Some(hooks) = rt.capi_hooks() {
        (hooks.finalize)(rt, object);
    }
}
