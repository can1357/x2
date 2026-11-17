//! Allocator hooks of `pymem.h` and `objimpl.h`, and the `PyUnstable_GC_VisitObjects` callback type.

#![expect(non_camel_case_types, reason = "CPython names")]

use core::ffi::{c_int, c_void};

use super::object::PyObject;

/// C `PyMemAllocatorDomain`: which allocator family `PyMem_GetAllocator` addresses.
pub type PyMemAllocatorDomain = c_int;
/// `PyMem_RawMalloc` family.
pub const PYMEM_DOMAIN_RAW: PyMemAllocatorDomain = 0;
/// `PyMem_Malloc` family.
pub const PYMEM_DOMAIN_MEM: PyMemAllocatorDomain = 1;
/// `PyObject_Malloc` family.
pub const PYMEM_DOMAIN_OBJ: PyMemAllocatorDomain = 2;

/// C `PyMemAllocatorEx`: a custom allocator.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PyMemAllocatorEx {
    /// Context passed to every function.
    pub ctx: *mut c_void,
    /// `malloc(ctx, size)`.
    pub malloc: Option<unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void>,
    /// `calloc(ctx, nelem, elsize)`.
    pub calloc: Option<unsafe extern "C" fn(*mut c_void, usize, usize) -> *mut c_void>,
    /// `realloc(ctx, ptr, new_size)`.
    pub realloc: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void>,
    /// `free(ctx, ptr)`.
    pub free: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
}

/// C `PyObjectArenaAllocator`: the arena allocator of `PyObject_Malloc`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PyObjectArenaAllocator {
    /// Context passed to every function.
    pub ctx: *mut c_void,
    /// `alloc(ctx, size)`.
    pub alloc: Option<unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void>,
    /// `free(ctx, ptr, size)`.
    pub free: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize)>,
}

/// C `gcvisitobjects_t`: `PyUnstable_GC_VisitObjects` callback, returning 0 to stop.
pub type gcvisitobjects_t = Option<unsafe extern "C" fn(*mut PyObject, *mut c_void) -> c_int>;
