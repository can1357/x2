//! `PyTraceMalloc_Track`/`PyTraceMalloc_Untrack` (`cpython/tracemalloc.h`).
//!
//! Memory blocks an extension reports (numpy's array data) count as external heap bytes, so
//! large C buffers pace collections (`docs/contracts/capi.md` §11).
//!
//! While `tracemalloc` traces (ADR 0024, 0054) the block is also traced in its domain with the
//! current traceback (`vm::tracemalloc`) and both functions return 0; otherwise `-2`, as CPython.
//! The reported sizes always feed `Heap::note_external_alloc`/`note_external_free`. The block table is process-wide, as
//! CPython's trace table is part of `_PyRuntime`; [`reset`] empties it when an interpreter binds.

use core::ffi::{c_int, c_uint};
use core::hash::BuildHasherDefault;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use crate::mirror::AddrHasher;

/// `(domain, address)` of a tracked block → its reported size.
type Blocks = HashMap<(c_uint, usize), usize, BuildHasherDefault<AddrHasher>>;

/// The blocks reported by `PyTraceMalloc_Track` and not untracked yet.
static BLOCKS: Mutex<Blocks> = Mutex::new(HashMap::with_hasher(BuildHasherDefault::new()));

/// What both functions return while tracemalloc is not tracing.
const NOT_TRACING: c_int = -2;

/// The result for a block `traced` or not.
const fn status(traced: bool) -> c_int {
    if traced { 0 } else { NOT_TRACING }
}

/// Forgets the blocks of a previous interpreter (their bytes were counted by its heap).
pub(crate) fn reset() {
    BLOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// `PyTraceMalloc_Track`: counts `size` bytes at `ptr` in `domain` as external heap memory
/// (replacing the size of a block tracked before) and traces it; 0, or `-2` when not tracing.
///
/// # Safety
/// Called on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTraceMalloc_Track(domain: c_uint, ptr: usize, size: usize) -> c_int {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    let previous = BLOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((domain, ptr), size);
    let heap = rt.heap_mut();
    if let Some(previous) = previous {
        heap.note_external_free(previous);
    }
    heap.note_external_alloc(size);
    status(vm::tracemalloc::track(domain, ptr, size))
}

/// `PyTraceMalloc_Untrack`: gives back the bytes of a block tracked at `ptr` in `domain`
/// (nothing for an unknown block) and drops its trace; 0, or `-2` when not tracing.
///
/// # Safety
/// Called on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTraceMalloc_Untrack(domain: c_uint, ptr: usize) -> c_int {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    let removed = BLOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(domain, ptr));
    if let Some(size) = removed {
        rt.heap_mut().note_external_free(size);
    }
    status(vm::tracemalloc::untrack(domain, ptr))
}
