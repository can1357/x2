//! The memory allocator domains of `pymem.h` and `objimpl.h` (`docs/contracts/capi.md` §11).
//!
//! `PyMem_Raw*`, `PyMem_*` and the `PyObject_Malloc` family, `PyMem_GetAllocator`/
//! `PyMem_SetAllocator` hooks, the debug hooks of `PyMem_SetupDebugHooks`
//! (`PYTHONMALLOC=debug`) and the arena allocator.
//!
//! Each domain is a `PyMemAllocatorEx` table, as CPython's `_PyRuntime.allocators`: process-wide,
//! usable before the C API is bound and (for the RAW domain) from any thread. RAW and MEM
//! default to the system allocator (`PyMem_Malloc(0)` is `malloc(1)`: a unique non-NULL
//! pointer); OBJ defaults to [`crate::alloc`]'s head blocks. The debug hooks of the RAW and MEM
//! domains are CPython's (size/API-id prefix, forbidden-byte pads, clean and dead fill bytes,
//! fatal errors on a bad pad or API). The OBJ hook checks the interpreter thread and fills new
//! blocks with the clean byte but adds no prefix: an OBJ block must keep its head at `op - 32`.

use core::ffi::c_void;
use core::ptr::null_mut;
use std::io::Write as _;
use std::sync::{Mutex, PoisonError};

use crate::alloc;
use crate::ffi::{
    PYMEM_DOMAIN_MEM, PYMEM_DOMAIN_OBJ, PYMEM_DOMAIN_RAW, PyMemAllocatorDomain, PyMemAllocatorEx,
    PyObjectArenaAllocator,
};

/// Largest request any allocator accepts (`PY_SSIZE_T_MAX`).
const MAX_REQUEST: usize = isize::MAX as usize;

/// The default allocator of the RAW and MEM domains: the system `malloc` family.
const SYSTEM: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: null_mut(),
    malloc: Some(system_malloc),
    calloc: Some(system_calloc),
    realloc: Some(system_realloc),
    free: Some(system_free),
};

/// The default allocator of the OBJ domain: head blocks.
const OBJECTS: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: null_mut(),
    malloc: Some(alloc::obj_malloc),
    calloc: Some(alloc::obj_calloc),
    realloc: Some(alloc::obj_realloc),
    free: Some(alloc::obj_free),
};

/// The allocator of each domain, indexed by `PyMemAllocatorDomain`.
static mut DOMAINS: [PyMemAllocatorEx; 3] = [SYSTEM, SYSTEM, OBJECTS];

/// Serialises `PyMem_GetAllocator`/`PyMem_SetAllocator`/`PyMem_SetupDebugHooks` and the arena
/// allocator (CPython's `ALLOCATORS_MUTEX`); calls through the tables read them unlocked.
static LOCK: Mutex<()> = Mutex::new(());

/// The arena allocator (`PyObject_GetArenaAllocator`); x2 has no pymalloc arenas, so it is
/// only stored and handed back, with CPython's `mmap`-based default.
static mut ARENA: PyObjectArenaAllocator = PyObjectArenaAllocator {
    ctx: null_mut(),
    alloc: Some(arena_mmap),
    free: Some(arena_munmap),
};

/// One debug hook: the API id written into its blocks and the allocator it wraps.
#[repr(C)]
struct DebugApi {
    /// `'r'`, `'m'` or `'o'`.
    id: u8,
    /// The wrapped allocator.
    wrapped: PyMemAllocatorEx,
}

/// The debug hook state of each domain; a domain is hooked while its table's `ctx` points here.
static mut DEBUG: [DebugApi; 3] = [
    DebugApi {
        id: b'r',
        wrapped: SYSTEM,
    },
    DebugApi {
        id: b'm',
        wrapped: SYSTEM,
    },
    DebugApi {
        id: b'o',
        wrapped: OBJECTS,
    },
];

/// `sizeof(size_t)`: the width of the size field and of each pad.
const SST: usize = size_of::<usize>();
/// `PYMEM_DEBUG_EXTRA_BYTES`: size field, API id and pads.
const DEBUG_EXTRA: usize = 3 * SST;
/// `PYMEM_CLEANBYTE`: fills newly allocated memory.
const CLEANBYTE: u8 = 0xCD;
/// `PYMEM_DEADBYTE`: fills freed memory.
const DEADBYTE: u8 = 0xDD;
/// `PYMEM_FORBIDDENBYTE`: the pads around a block.
const FORBIDDENBYTE: u8 = 0xFD;
/// Bytes saved at each end of a block across a debug realloc (CPython's `ERASED_SIZE`).
const ERASED_SIZE: usize = 64;

/// The domain index of `domain`, or `None` for an unknown domain.
const fn index_of(domain: PyMemAllocatorDomain) -> Option<usize> {
    match domain {
        PYMEM_DOMAIN_RAW => Some(0),
        PYMEM_DOMAIN_MEM => Some(1),
        PYMEM_DOMAIN_OBJ => Some(2),
        _ => None,
    }
}

/// The current allocator of domain `index` (0..3).
fn table(index: usize) -> PyMemAllocatorEx {
    // SAFETY: the tables are plain data; a concurrent `PyMem_SetAllocator` is the caller's race,
    // as in CPython. `index` is a constant below 3 at every call site.
    unsafe { DOMAINS[index] }
}

/// Whether an uninitialized OBJ block can be allocated directly instead of going through the
/// raw-block callback. Hooks (including the debug allocator) must still see the allocation.
#[inline]
pub(crate) fn uses_default_object_malloc() -> bool {
    let allocator = table(2);
    allocator.ctx.is_null()
        && allocator.malloc.is_some_and(|malloc| {
            core::ptr::fn_addr_eq(
                malloc,
                alloc::obj_malloc as unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void,
            )
        })
}

/// Whether a zeroed OBJ block can be initialized directly instead of going through the
/// raw-block callback. Hooks (including the debug allocator) must still see the allocation.
#[inline]
pub(crate) fn uses_default_object_calloc() -> bool {
    let allocator = table(2);
    allocator.ctx.is_null()
        && allocator.calloc.is_some_and(|calloc| {
            core::ptr::fn_addr_eq(
                calloc,
                alloc::obj_calloc as unsafe extern "C" fn(*mut c_void, usize, usize) -> *mut c_void,
            )
        })
}

/// Whether an OBJ block can be freed directly through `alloc::obj_free`.
#[inline]
pub(crate) fn uses_default_object_free() -> bool {
    let allocator = table(2);
    allocator.ctx.is_null()
        && allocator.free.is_some_and(|free| {
            core::ptr::fn_addr_eq(
                free,
                alloc::obj_free as unsafe extern "C" fn(*mut c_void, *mut c_void),
            )
        })
}

/// Calls `malloc` of `allocator` (NULL when the hook left it unset).
unsafe fn call_malloc(allocator: PyMemAllocatorEx, size: usize) -> *mut c_void {
    match allocator.malloc {
        // SAFETY: an installed allocator function with its own context.
        Some(malloc) => unsafe { malloc(allocator.ctx, size) },
        None => null_mut(),
    }
}

/// Calls `calloc` of `allocator`.
unsafe fn call_calloc(allocator: PyMemAllocatorEx, nelem: usize, elsize: usize) -> *mut c_void {
    match allocator.calloc {
        // SAFETY: as for `call_malloc`.
        Some(calloc) => unsafe { calloc(allocator.ctx, nelem, elsize) },
        None => null_mut(),
    }
}

/// Calls `realloc` of `allocator`.
unsafe fn call_realloc(allocator: PyMemAllocatorEx, ptr: *mut c_void, size: usize) -> *mut c_void {
    match allocator.realloc {
        // SAFETY: as for `call_malloc`; `ptr` came from this allocator (caller contract).
        Some(realloc) => unsafe { realloc(allocator.ctx, ptr, size) },
        None => null_mut(),
    }
}

/// Calls `free` of `allocator`.
unsafe fn call_free(allocator: PyMemAllocatorEx, ptr: *mut c_void) {
    if let Some(free) = allocator.free {
        // SAFETY: as for `call_realloc`.
        unsafe { free(allocator.ctx, ptr) };
    }
}

/// True when `nelem * elsize` exceeds `PY_SSIZE_T_MAX` (CPython's calloc guard).
const fn calloc_too_big(nelem: usize, elsize: usize) -> bool {
    elsize != 0 && nelem > MAX_REQUEST / elsize
}

// ---- the system allocator -----------------------------------------------------------------

/// `_PyMem_RawMalloc`: `malloc`, with `malloc(0)` as `malloc(1)`.
unsafe extern "C" fn system_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: malloc has no preconditions.
    unsafe { libc::malloc(size.max(1)) }
}

/// `_PyMem_RawCalloc`: `calloc`, with an empty request as `calloc(1, 1)`.
unsafe extern "C" fn system_calloc(_ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    let (nelem, elsize) = if nelem == 0 || elsize == 0 {
        (1, 1)
    } else {
        (nelem, elsize)
    };
    // SAFETY: calloc has no preconditions (it checks the product itself).
    unsafe { libc::calloc(nelem, elsize) }
}

/// `_PyMem_RawRealloc`: `realloc`, with size 0 as 1.
unsafe extern "C" fn system_realloc(
    _ctx: *mut c_void,
    ptr: *mut c_void,
    size: usize,
) -> *mut c_void {
    // SAFETY: `ptr` is null or a live block of the system allocator (caller contract).
    unsafe { libc::realloc(ptr, size.max(1)) }
}

/// `_PyMem_RawFree`: `free`.
unsafe extern "C" fn system_free(_ctx: *mut c_void, ptr: *mut c_void) {
    // SAFETY: `ptr` is null or a live block of the system allocator (caller contract).
    unsafe { libc::free(ptr) };
}

/// `_PyObject_ArenaMmap`: an anonymous private mapping, or NULL.
unsafe extern "C" fn arena_mmap(_ctx: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: an anonymous mapping has no preconditions; failure is checked.
    let block = unsafe {
        libc::mmap(
            null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if block == libc::MAP_FAILED {
        null_mut()
    } else {
        block
    }
}

/// `_PyObject_ArenaMunmap`: unmaps an arena.
unsafe extern "C" fn arena_munmap(_ctx: *mut c_void, ptr: *mut c_void, size: usize) {
    // SAFETY: `ptr`/`size` describe a mapping made by `arena_mmap` (caller contract).
    unsafe { libc::munmap(ptr, size) };
}

// ---- exported front ends --------------------------------------------------------------------

/// `PyMem_RawMalloc`: `size` bytes from the RAW domain (NULL over `PY_SSIZE_T_MAX`).
///
/// # Safety
/// Any thread; the RAW allocator is thread-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_RawMalloc(size: usize) -> *mut c_void {
    if size > MAX_REQUEST {
        return null_mut();
    }
    // SAFETY: the RAW domain's allocator.
    let ptr = unsafe { call_malloc(table(0), size) };
    if !ptr.is_null() {
        vm::tracemalloc::raw_block(0, ptr.addr(), size);
    }
    ptr
}

/// `PyMem_RawCalloc`: zeroed `nelem * elsize` bytes from the RAW domain (NULL on overflow).
///
/// # Safety
/// As for [`PyMem_RawMalloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_RawCalloc(nelem: usize, elsize: usize) -> *mut c_void {
    if calloc_too_big(nelem, elsize) {
        return null_mut();
    }
    // SAFETY: the RAW domain's allocator.
    let ptr = unsafe { call_calloc(table(0), nelem, elsize) };
    if !ptr.is_null() {
        vm::tracemalloc::raw_block(0, ptr.addr(), nelem * elsize);
    }
    ptr
}

/// `PyMem_RawRealloc`: resizes a RAW block (NULL ptr allocates; NULL result keeps the block).
///
/// # Safety
/// `ptr` is NULL or a live block of the RAW domain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_RawRealloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    if new_size > MAX_REQUEST {
        return null_mut();
    }
    // SAFETY: forwarded caller contract.
    let result = unsafe { call_realloc(table(0), ptr, new_size) };
    if !result.is_null() {
        vm::tracemalloc::raw_block(ptr.addr(), result.addr(), new_size);
    }
    result
}

/// `PyMem_RawFree`: releases a RAW block (NULL is ignored).
///
/// # Safety
/// `ptr` is NULL or a live block of the RAW domain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_RawFree(ptr: *mut c_void) {
    if !ptr.is_null() {
        vm::tracemalloc::raw_block(ptr.addr(), 0, 0);
    }
    // SAFETY: forwarded caller contract.
    unsafe { call_free(table(0), ptr) };
}

/// `PyMem_Malloc`: `size` bytes from the MEM domain (NULL over `PY_SSIZE_T_MAX`).
///
/// # Safety
/// On the interpreter thread (CPython: with the GIL held).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_Malloc(size: usize) -> *mut c_void {
    if size > MAX_REQUEST {
        return null_mut();
    }
    // SAFETY: the MEM domain's allocator.
    unsafe { call_malloc(table(1), size) }
}

/// `PyMem_Calloc`: zeroed `nelem * elsize` bytes from the MEM domain (NULL on overflow).
///
/// # Safety
/// As for [`PyMem_Malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_Calloc(nelem: usize, elsize: usize) -> *mut c_void {
    if calloc_too_big(nelem, elsize) {
        return null_mut();
    }
    // SAFETY: the MEM domain's allocator.
    unsafe { call_calloc(table(1), nelem, elsize) }
}

/// `PyMem_Realloc`: resizes a MEM block (NULL ptr allocates; NULL result keeps the block).
///
/// # Safety
/// `ptr` is NULL or a live block of the MEM domain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_Realloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    if new_size > MAX_REQUEST {
        return null_mut();
    }
    // SAFETY: forwarded caller contract.
    unsafe { call_realloc(table(1), ptr, new_size) }
}

/// `PyMem_Free`: releases a MEM block (NULL is ignored).
///
/// # Safety
/// `ptr` is NULL or a live block of the MEM domain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_Free(ptr: *mut c_void) {
    // SAFETY: forwarded caller contract.
    unsafe { call_free(table(1), ptr) };
}

/// `PyObject_Malloc`: `size` bytes from the OBJ domain (a head block by default; NULL over
/// `PY_SSIZE_T_MAX`).
///
/// # Safety
/// On the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Malloc(size: usize) -> *mut c_void {
    if size > MAX_REQUEST {
        return null_mut();
    }
    // SAFETY: the OBJ domain's allocator.
    unsafe { call_malloc(table(2), size) }
}

/// `PyObject_Calloc`: zeroed `nelem * elsize` bytes from the OBJ domain (NULL on overflow).
///
/// # Safety
/// As for [`PyObject_Malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Calloc(nelem: usize, elsize: usize) -> *mut c_void {
    if calloc_too_big(nelem, elsize) {
        return null_mut();
    }
    // SAFETY: the OBJ domain's allocator.
    unsafe { call_calloc(table(2), nelem, elsize) }
}

/// `PyObject_Realloc`: resizes an OBJ block, rebinding a live object that moves.
///
/// # Safety
/// `ptr` is NULL or a live block of the OBJ domain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Realloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    if new_size > MAX_REQUEST {
        return null_mut();
    }
    // SAFETY: forwarded caller contract.
    unsafe { call_realloc(table(2), ptr, new_size) }
}

/// `PyObject_Free`: releases an OBJ block (an object's binding and pins go with it).
///
/// # Safety
/// `ptr` is NULL or a live block of the OBJ domain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Free(ptr: *mut c_void) {
    // SAFETY: forwarded caller contract.
    unsafe { call_free(table(2), ptr) };
}

/// `PyMem_GetAllocator`: copies the allocator of `domain` (all NULL for an unknown domain).
///
/// # Safety
/// `allocator` points to writable storage for a `PyMemAllocatorEx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_GetAllocator(
    domain: PyMemAllocatorDomain,
    allocator: *mut PyMemAllocatorEx,
) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let current = index_of(domain).map_or(
        PyMemAllocatorEx {
            ctx: null_mut(),
            malloc: None,
            calloc: None,
            realloc: None,
            free: None,
        },
        table,
    );
    // SAFETY: writable storage (caller contract).
    unsafe { allocator.write(current) };
}

/// `PyMem_SetAllocator`: installs `*allocator` for `domain` (an unknown domain is ignored).
///
/// # Safety
/// `allocator` points to a valid `PyMemAllocatorEx`; blocks allocated before stay with the
/// allocator that made them (the caller's hook must wrap the previous one).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_SetAllocator(
    domain: PyMemAllocatorDomain,
    allocator: *mut PyMemAllocatorEx,
) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(index) = index_of(domain) {
        // SAFETY: a valid allocator (caller contract); the tables are written under the lock.
        unsafe { DOMAINS[index] = allocator.read() };
    }
}

/// `PyMem_SetupDebugHooks`: wraps each domain's allocator in the debug hooks (once per domain).
///
/// # Safety
/// No block allocated by a domain before its hook was installed is freed through it later
/// (as in CPython, which installs them at startup).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMem_SetupDebugHooks() {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: the tables are written under the lock; each debug context is a static.
    unsafe { install_debug_hooks() };
}

/// Installs the debug hook of every domain not hooked yet (the lock is held).
unsafe fn install_debug_hooks() {
    type Hooks = (
        unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void,
        unsafe extern "C" fn(*mut c_void, usize, usize) -> *mut c_void,
        unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
        unsafe extern "C" fn(*mut c_void, *mut c_void),
    );
    let hooks: [Hooks; 3] = [
        (
            debug_raw_malloc,
            debug_raw_calloc,
            debug_raw_realloc,
            debug_raw_free,
        ),
        (debug_malloc, debug_calloc, debug_realloc, debug_free),
        (
            debug_obj_malloc,
            debug_obj_calloc,
            debug_obj_realloc,
            debug_obj_free,
        ),
    ];
    for (index, (malloc, calloc, realloc, free)) in hooks.into_iter().enumerate() {
        // SAFETY: the debug states are statics; the tables are written under the lock.
        unsafe {
            let ctx = (&raw mut DEBUG).cast::<DebugApi>().add(index);
            let current = table(index);
            if current.ctx == ctx.cast::<c_void>() {
                continue;
            }
            (*ctx).wrapped = current;
            DOMAINS[index] = PyMemAllocatorEx {
                ctx: ctx.cast(),
                malloc: Some(malloc),
                calloc: Some(calloc),
                realloc: Some(realloc),
                free: Some(free),
            };
        }
    }
}

/// Installs the debug hooks when `PYTHONMALLOC` asks for them (`debug` or `<name>_debug`); the
/// other allocator names keep the system allocator (x2 has no pymalloc or mimalloc).
pub(crate) fn configure_from_env() {
    let Some(value) = std::env::var_os("PYTHONMALLOC") else {
        return;
    };
    let value = value.to_string_lossy();
    if value == "debug" || (value.len() > 6 && value.ends_with("_debug")) {
        // SAFETY: called while binding the C API, before extension code allocates.
        unsafe { PyMem_SetupDebugHooks() };
    }
}

/// `PyObject_GetArenaAllocator`: copies the arena allocator.
///
/// # Safety
/// `allocator` points to writable storage for a `PyObjectArenaAllocator`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetArenaAllocator(allocator: *mut PyObjectArenaAllocator) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: writable storage (caller contract); the arena state is read under the lock.
    unsafe { allocator.write(ARENA) };
}

/// `PyObject_SetArenaAllocator`: replaces the arena allocator (x2 allocates no arenas).
///
/// # Safety
/// `allocator` points to a valid `PyObjectArenaAllocator`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SetArenaAllocator(allocator: *mut PyObjectArenaAllocator) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: a valid allocator (caller contract); written under the lock.
    unsafe { ARENA = allocator.read() };
}

// ---- debug hooks ------------------------------------------------------------------------------

/// Writes `n` big-endian at `p` (`write_size_t`).
const unsafe fn write_size(p: *mut u8, n: usize) {
    // SAFETY: `p` has `SST` writable bytes (caller contract).
    unsafe { p.cast::<[u8; SST]>().write_unaligned(n.to_be_bytes()) };
}

/// Reads a big-endian size at `p` (`read_size_t`).
const unsafe fn read_size(p: *const u8) -> usize {
    // SAFETY: `p` has `SST` readable bytes (caller contract).
    usize::from_be_bytes(unsafe { p.cast::<[u8; SST]>().read_unaligned() })
}

/// Writes the prefix (size, API id, leading pad) and the trailing pad around `nbytes` data
/// bytes starting at `head + 2 * SST`; returns the data pointer.
unsafe fn decorate(head: *mut u8, id: u8, nbytes: usize) -> *mut u8 {
    // SAFETY: `head` has `nbytes + DEBUG_EXTRA` writable bytes (caller contract).
    unsafe {
        write_size(head, nbytes);
        *head.add(SST) = id;
        head.add(SST + 1).write_bytes(FORBIDDENBYTE, SST - 1);
        let data = head.add(2 * SST);
        data.add(nbytes).write_bytes(FORBIDDENBYTE, SST);
        data
    }
}

/// The debug context behind `ctx`.
unsafe fn api<'a>(ctx: *mut c_void) -> &'a DebugApi {
    // SAFETY: the debug tables pass one of the `DEBUG` statics as their context.
    unsafe { &*ctx.cast::<DebugApi>() }
}

/// `_PyMem_DebugRawAlloc`.
unsafe fn debug_raw_alloc(zeroed: bool, ctx: *mut c_void, nbytes: usize) -> *mut c_void {
    // SAFETY: a debug context (installed table).
    let api = unsafe { api(ctx) };
    if nbytes > MAX_REQUEST - DEBUG_EXTRA {
        return null_mut();
    }
    let total = nbytes + DEBUG_EXTRA;
    // SAFETY: the wrapped allocator.
    let head = unsafe {
        if zeroed {
            call_calloc(api.wrapped, 1, total)
        } else {
            call_malloc(api.wrapped, total)
        }
    }
    .cast::<u8>();
    if head.is_null() {
        return null_mut();
    }
    // SAFETY: `total` bytes at `head`.
    unsafe {
        let data = decorate(head, api.id, nbytes);
        if nbytes > 0 && !zeroed {
            data.write_bytes(CLEANBYTE, nbytes);
        }
        data.cast()
    }
}

/// `_PyMem_DebugRawMalloc`.
unsafe extern "C" fn debug_raw_malloc(ctx: *mut c_void, nbytes: usize) -> *mut c_void {
    // SAFETY: forwarded table contract.
    unsafe { debug_raw_alloc(false, ctx, nbytes) }
}

/// `_PyMem_DebugRawCalloc`.
unsafe extern "C" fn debug_raw_calloc(
    ctx: *mut c_void,
    nelem: usize,
    elsize: usize,
) -> *mut c_void {
    let Some(nbytes) = nelem.checked_mul(elsize) else {
        return null_mut();
    };
    // SAFETY: forwarded table contract.
    unsafe { debug_raw_alloc(true, ctx, nbytes) }
}

/// `_PyMem_DebugRawFree`: checks the pads, fills the block with the dead byte, frees it.
unsafe extern "C" fn debug_raw_free(ctx: *mut c_void, p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: a debug context; `p` is a block of this hook (checked first).
    unsafe {
        let api = api(ctx);
        check_address("_PyMem_DebugRawFree", api.id, p.cast());
        let head = p.cast::<u8>().sub(2 * SST);
        let nbytes = read_size(head);
        head.write_bytes(DEADBYTE, nbytes + DEBUG_EXTRA);
        call_free(api.wrapped, head.cast());
    }
}

/// `_PyMem_DebugRawRealloc`: checks the pads, resizes, rewrites the decorations and fills grown
/// memory with the clean byte.
unsafe extern "C" fn debug_raw_realloc(
    ctx: *mut c_void,
    p: *mut c_void,
    nbytes: usize,
) -> *mut c_void {
    if p.is_null() {
        // SAFETY: forwarded table contract.
        return unsafe { debug_raw_alloc(false, ctx, nbytes) };
    }
    // SAFETY: a debug context; `p` is a block of this hook (checked first).
    unsafe {
        let api = api(ctx);
        check_address("_PyMem_DebugRawRealloc", api.id, p.cast());
        let data = p.cast::<u8>();
        let head = data.sub(2 * SST);
        let original = read_size(head);
        if nbytes > MAX_REQUEST - DEBUG_EXTRA {
            return null_mut();
        }
        let total = nbytes + DEBUG_EXTRA;
        // Mark the decorations and the ends of the data dead, keeping a copy of the data bytes
        // erased, so a moved block's old copy reads as freed memory.
        let mut save = [0_u8; 2 * ERASED_SIZE];
        let tail = data.add(original);
        if original <= save.len() {
            data.copy_to_nonoverlapping(save.as_mut_ptr(), original);
            head.write_bytes(DEADBYTE, original + DEBUG_EXTRA);
        } else {
            data.copy_to_nonoverlapping(save.as_mut_ptr(), ERASED_SIZE);
            head.write_bytes(DEADBYTE, ERASED_SIZE + 2 * SST);
            tail.sub(ERASED_SIZE)
                .copy_to_nonoverlapping(save.as_mut_ptr().add(ERASED_SIZE), ERASED_SIZE);
            tail.sub(ERASED_SIZE)
                .write_bytes(DEADBYTE, ERASED_SIZE + DEBUG_EXTRA - 2 * SST);
        }
        let moved = call_realloc(api.wrapped, head.cast(), total).cast::<u8>();
        let (head, nbytes) = if moved.is_null() {
            (head, original)
        } else {
            (moved, nbytes)
        };
        let data = decorate(head, api.id, nbytes);
        if original <= save.len() {
            save.as_ptr()
                .copy_to_nonoverlapping(data, nbytes.min(original));
        } else {
            save.as_ptr()
                .copy_to_nonoverlapping(data, nbytes.min(ERASED_SIZE));
            let start = original - ERASED_SIZE;
            if nbytes > start {
                save.as_ptr()
                    .add(ERASED_SIZE)
                    .copy_to_nonoverlapping(data.add(start), (nbytes - start).min(ERASED_SIZE));
            }
        }
        if moved.is_null() {
            return null_mut();
        }
        if nbytes > original {
            data.add(original).write_bytes(CLEANBYTE, nbytes - original);
        }
        data.cast()
    }
}

/// `_PyMem_DebugCheckGIL`: the MEM and OBJ hooks run on the interpreter thread only.
fn check_gil(func: &str) {
    let on_thread = crate::is_initialized() && crate::runtime::holds_gil_here();
    if !on_thread {
        crate::fatal(&format!(
            "{func}: Python memory allocator called without holding the GIL"
        ));
    }
}

/// `_PyMem_DebugMalloc`.
unsafe extern "C" fn debug_malloc(ctx: *mut c_void, nbytes: usize) -> *mut c_void {
    check_gil("_PyMem_DebugMalloc");
    // SAFETY: forwarded table contract.
    unsafe { debug_raw_malloc(ctx, nbytes) }
}

/// `_PyMem_DebugCalloc`.
unsafe extern "C" fn debug_calloc(ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    check_gil("_PyMem_DebugCalloc");
    // SAFETY: forwarded table contract.
    unsafe { debug_raw_calloc(ctx, nelem, elsize) }
}

/// `_PyMem_DebugRealloc`.
unsafe extern "C" fn debug_realloc(ctx: *mut c_void, p: *mut c_void, nbytes: usize) -> *mut c_void {
    check_gil("_PyMem_DebugRealloc");
    // SAFETY: forwarded table contract.
    unsafe { debug_raw_realloc(ctx, p, nbytes) }
}

/// `_PyMem_DebugFree`.
unsafe extern "C" fn debug_free(ctx: *mut c_void, p: *mut c_void) {
    check_gil("_PyMem_DebugFree");
    // SAFETY: forwarded table contract.
    unsafe { debug_raw_free(ctx, p) };
}

/// The OBJ debug hook's malloc: the wrapped block filled with the clean byte.
unsafe extern "C" fn debug_obj_malloc(ctx: *mut c_void, nbytes: usize) -> *mut c_void {
    check_gil("_PyMem_DebugMalloc");
    // SAFETY: a debug context; the wrapped allocator returns `nbytes` writable bytes.
    unsafe {
        let p = call_malloc(api(ctx).wrapped, nbytes);
        if !p.is_null() {
            p.cast::<u8>().write_bytes(CLEANBYTE, nbytes);
        }
        p
    }
}

/// The OBJ debug hook's calloc.
unsafe extern "C" fn debug_obj_calloc(
    ctx: *mut c_void,
    nelem: usize,
    elsize: usize,
) -> *mut c_void {
    check_gil("_PyMem_DebugCalloc");
    // SAFETY: a debug context.
    unsafe { call_calloc(api(ctx).wrapped, nelem, elsize) }
}

/// The OBJ debug hook's realloc.
unsafe extern "C" fn debug_obj_realloc(
    ctx: *mut c_void,
    p: *mut c_void,
    nbytes: usize,
) -> *mut c_void {
    check_gil("_PyMem_DebugRealloc");
    // SAFETY: a debug context; `p` came from the wrapped allocator.
    unsafe { call_realloc(api(ctx).wrapped, p, nbytes) }
}

/// The OBJ debug hook's free.
unsafe extern "C" fn debug_obj_free(ctx: *mut c_void, p: *mut c_void) {
    check_gil("_PyMem_DebugFree");
    // SAFETY: a debug context; `p` came from the wrapped allocator.
    unsafe { call_free(api(ctx).wrapped, p) };
}

/// `_PyMem_DebugCheckAddress`: a bad API id or pad byte dumps the block and is fatal.
unsafe fn check_address(func: &str, id: u8, p: *const u8) {
    // SAFETY: `p` is a block of a debug hook (caller contract); the prefix is read first so a
    // corrupted size is never used before the leading pad was checked.
    unsafe {
        let found = *p.sub(SST);
        if found != id {
            dump_address(p);
            crate::fatal(&format!(
                "{func}: bad ID: Allocated using API '{}', verified using API '{}'",
                char::from(found),
                char::from(id)
            ));
        }
        if (1..SST).any(|i| *p.sub(i) != FORBIDDENBYTE) {
            dump_address(p);
            crate::fatal(&format!("{func}: bad leading pad byte"));
        }
        let tail = p.add(read_size(p.sub(2 * SST)));
        if (0..SST).any(|i| *tail.add(i) != FORBIDDENBYTE) {
            dump_address(p);
            crate::fatal(&format!("{func}: bad trailing pad byte"));
        }
    }
}

/// `_PyObject_DebugDumpAddress`: describes a debug block on stderr.
unsafe fn dump_address(p: *const u8) {
    let mut out = std::io::stderr().lock();
    // SAFETY: `p` is a debug block whose leading pad was written by `decorate` (caller
    // contract); the tail is read only after the size was printed, as CPython does.
    unsafe {
        let _ = writeln!(
            out,
            "Debug memory block at address p={p:p}: API '{}'",
            char::from(*p.sub(SST))
        );
        let nbytes = read_size(p.sub(2 * SST));
        let _ = writeln!(out, "    {nbytes} bytes originally requested");
        let _ = write!(out, "    The {} pad bytes at p-{} are ", SST - 1, SST - 1);
        if (1..SST).all(|i| *p.sub(i) == FORBIDDENBYTE) {
            let _ = writeln!(out, "FORBIDDENBYTE, as expected.");
        } else {
            let _ = writeln!(out, "not all FORBIDDENBYTE (0x{FORBIDDENBYTE:02x}):");
            for i in (1..SST).rev() {
                let byte = *p.sub(i);
                let ouch = if byte == FORBIDDENBYTE {
                    ""
                } else {
                    " *** OUCH"
                };
                let _ = writeln!(out, "        at p-{i}: 0x{byte:02x}{ouch}");
            }
            let _ = writeln!(
                out,
                "    Because memory is corrupted at the start, the count of bytes requested\n       may be bogus, and checking the trailing pad bytes may segfault."
            );
        }
        let tail = p.add(nbytes);
        let _ = write!(out, "    The {SST} pad bytes at tail={tail:p} are ");
        if (0..SST).all(|i| *tail.add(i) == FORBIDDENBYTE) {
            let _ = writeln!(out, "FORBIDDENBYTE, as expected.");
        } else {
            let _ = writeln!(out, "not all FORBIDDENBYTE (0x{FORBIDDENBYTE:02x}):");
            for i in 0..SST {
                let byte = *tail.add(i);
                let ouch = if byte == FORBIDDENBYTE {
                    ""
                } else {
                    " *** OUCH"
                };
                let _ = writeln!(out, "        at tail+{i}: 0x{byte:02x}{ouch}");
            }
        }
        if nbytes > 0 {
            let _ = write!(out, "    Data at p:");
            let head = nbytes.min(8);
            for i in 0..head {
                let _ = write!(out, " {:02x}", *p.add(i));
            }
            if nbytes > head {
                let start = if nbytes - head > 8 {
                    let _ = write!(out, " ...");
                    nbytes - 8
                } else {
                    head
                };
                for i in start..nbytes {
                    let _ = write!(out, " {:02x}", *p.add(i));
                }
            }
            let _ = writeln!(out);
        }
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use core::ffi::c_void;
    use core::ptr::null_mut;

    use super::{
        CLEANBYTE, DebugApi, FORBIDDENBYTE, SST, SYSTEM, check_address, debug_raw_calloc,
        debug_raw_free, debug_raw_malloc, debug_raw_realloc, read_size,
    };

    /// A RAW debug hook over the system allocator, not installed in any domain.
    fn hook() -> DebugApi {
        DebugApi {
            id: b'r',
            wrapped: SYSTEM,
        }
    }

    /// Asserts the decorations of a debug block of `nbytes` bytes.
    unsafe fn assert_decorated(p: *const u8, nbytes: usize) {
        // SAFETY: a live debug block of `nbytes` bytes (caller contract).
        unsafe {
            assert_eq!(read_size(p.sub(2 * SST)), nbytes);
            assert_eq!(*p.sub(SST), b'r');
            assert!((1..SST).all(|i| *p.sub(i) == FORBIDDENBYTE));
            assert!((0..SST).all(|i| *p.add(nbytes + i) == FORBIDDENBYTE));
            check_address("test", b'r', p);
        }
    }

    #[test]
    fn debug_blocks_are_decorated_filled_and_resized() {
        let mut api = hook();
        let ctx = (&raw mut api).cast::<c_void>();
        // SAFETY: every block comes from this hook and is used within its size.
        unsafe {
            let p = debug_raw_malloc(ctx, 10).cast::<u8>();
            assert_decorated(p, 10);
            assert!((0..10).all(|i| *p.add(i) == CLEANBYTE));
            p.write_bytes(7, 10);
            let q = debug_raw_realloc(ctx, p.cast(), 300).cast::<u8>();
            assert_decorated(q, 300);
            assert!((0..10).all(|i| *q.add(i) == 7));
            assert!((10..300).all(|i| *q.add(i) == CLEANBYTE));
            let r = debug_raw_realloc(ctx, q.cast(), 4).cast::<u8>();
            assert_decorated(r, 4);
            assert!((0..4).all(|i| *r.add(i) == 7));
            debug_raw_free(ctx, r.cast());
            let z = debug_raw_calloc(ctx, 4, 4).cast::<u8>();
            assert_decorated(z, 16);
            assert!((0..16).all(|i| *z.add(i) == 0));
            debug_raw_free(ctx, z.cast());
            debug_raw_free(ctx, null_mut());
            let empty = debug_raw_malloc(ctx, 0).cast::<u8>();
            assert_decorated(empty, 0);
            debug_raw_free(ctx, empty.cast());
        }
    }

    #[test]
    fn large_debug_reallocs_keep_the_data_at_both_ends() {
        let mut api = hook();
        let ctx = (&raw mut api).cast::<c_void>();
        // SAFETY: as above.
        unsafe {
            let p = debug_raw_malloc(ctx, 1000).cast::<u8>();
            for i in 0..1000 {
                *p.add(i) = (i % 251) as u8;
            }
            let grown = debug_raw_realloc(ctx, p.cast(), 2000).cast::<u8>();
            assert_decorated(grown, 2000);
            assert!((0..1000).all(|i| *grown.add(i) == (i % 251) as u8));
            assert!((1000..2000).all(|i| *grown.add(i) == CLEANBYTE));
            let shrunk = debug_raw_realloc(ctx, grown.cast(), 500).cast::<u8>();
            assert_decorated(shrunk, 500);
            assert!((0..500).all(|i| *shrunk.add(i) == (i % 251) as u8));
            debug_raw_free(ctx, shrunk.cast());
        }
    }
}
