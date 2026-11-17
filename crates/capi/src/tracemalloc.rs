//! `PyTraceMalloc_Track`/`PyTraceMalloc_Untrack` (`cpython/tracemalloc.h`).
//!
//! Memory blocks an extension reports (numpy's array data) count as external heap bytes, so
//! large C buffers pace collections (`docs/contracts/capi.md` §11).
//!
//! x2 records no per-allocation traces (ADR 0024), so both functions answer `-2`
//! ("tracemalloc is not tracing") as CPython does while tracing is off; the reported sizes still
//! feed `Heap::note_external_alloc`/`note_external_free`. The block table is process-wide, as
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

/// What both functions return: x2's tracemalloc keeps no per-block traces.
const NOT_TRACING: c_int = -2;

/// Forgets the blocks of a previous interpreter (their bytes were counted by its heap).
pub(crate) fn reset() {
    BLOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// `PyTraceMalloc_Track`: counts `size` bytes at `ptr` in `domain` as external heap memory
/// (replacing the size of a block tracked before); `-2`, as CPython while not tracing.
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
    NOT_TRACING
}

/// `PyTraceMalloc_Untrack`: gives back the bytes of a block tracked at `ptr` in `domain`
/// (nothing for an unknown block); `-2`, as CPython while not tracing.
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
    NOT_TRACING
}
