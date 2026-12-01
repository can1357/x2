//! Per-instance runtime state ([`InstanceRuntime`]) and the `extern "C"` helpers AOT code
//! calls through [`RUNTIME_HELPERS`].
//!
//! Every helper reaches its instance through [`VmCtx::instance`]. Helpers that can trap run
//! all their Rust work in an inner function returning `HelperResult`, so every `RefMut`,
//! `Rc` and allocation is dropped before [`wasm_raise_trap`] discards the helper's frame
//! (see [`crate::trap`]).

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::{ptr, slice};
use std::rc::{Rc, Weak};

use crate::runtime::memory::LinearMemory;
use crate::runtime::table::Table;
use crate::runtime::vmctx::{
    HostCaller, HostFuncEntry, ImportFunc, RuntimeHelpers, TableDesc, TableEntry, VmCtx, WasmVal,
};
use crate::trap::wasm_raise_trap;
use crate::types::{TrapCode, ValType, raw_words};

/// Everything an instance's compiled code reaches at run time, owned in one place.
///
/// Build it, box it, then call [`Self::sync_vmctx`]; the box must not move or drop while
/// its code runs. Afterwards keep the `VmCtx` in sync through [`Self::refresh_memory`] and
/// [`Self::refresh_tables`] whenever the embedder resizes a memory or table.
#[derive(Default)]
pub struct InstanceRuntime {
    /// Memories (imports first); memory 0 is cached in [`VmCtx::mem_base`] /
    /// [`VmCtx::mem_size`].
    pub memories: Vec<Rc<RefCell<LinearMemory>>>,
    /// Tables (imports first).
    pub tables: Vec<Rc<RefCell<Table>>>,
    /// Descriptor of each table, the array [`VmCtx::tables`] points at.
    pub table_descs: Vec<TableDesc>,
    /// Passive data segments by data index (`None` once dropped or for active segments).
    pub data_segments: Vec<Option<Box<[u8]>>>,
    /// Passive element segments by element index (`None` once dropped or for active and
    /// declarative segments).
    pub elem_segments: Vec<Option<Box<[TableEntry]>>>,
    /// Host functions callable through [`RuntimeHelpers::call_host`].
    pub host_funcs: Vec<Rc<HostFuncEntry>>,
    /// Canonical funcref record of every function (imports first); a funcref's handle is the
    /// address of its record, set by [`Self::sync_vmctx`].
    pub func_refs: Box<[TableEntry]>,
    /// Native entry of each defined function ([`VmCtx::defined_funcs`]).
    pub defined_funcs: Box<[*const u8]>,
    /// Imported functions ([`VmCtx::imported_funcs`]).
    pub imported_funcs: Box<[ImportFunc]>,
    /// Pointer to each global's value cell, imports first ([`VmCtx::globals`]).
    pub global_ptrs: Box<[*mut u128]>,
    /// Keeps every global cell (defined and imported) alive; `global_ptrs` point into them.
    pub owned_globals: Vec<Rc<Cell<u128>>>,
    /// Canonical signature id per type index ([`VmCtx::type_ids`]).
    pub type_ids: Box<[u32]>,
    /// The instance's context, pinned by its compiled code.
    pub vmctx: Box<VmCtx>,
    /// The instance this runtime belongs to, for the imported tables it writes into.
    pub(super) owner: Weak<super::InstanceInner>,
    /// How many of [`Self::tables`] are imports.
    pub(super) imported_tables: u32,
}

impl InstanceRuntime {
    /// Keeps this instance alive as long as funcref table `table_idx`, which it just wrote,
    /// when it imports that table: a slot may now name one of its functions. Its own tables
    /// go with it and need no such reference.
    pub(super) fn retain_in(&self, table_idx: u32, table: &mut Table) {
        if table_idx < self.imported_tables
            && table.elem_type() == ValType::FuncRef
            && let Some(owner) = self.owner.upgrade()
        {
            table.retain(&owner);
        }
    }

    /// Points the `VmCtx` at this runtime's arrays, helpers and memory 0, and gives every
    /// canonical funcref record its handle. Call once the runtime is boxed and complete.
    pub fn sync_vmctx(&mut self) {
        for record in self.func_refs.iter_mut() {
            record.extern_val = ptr::from_mut(record) as u64;
        }
        self.refresh_tables();
        self.refresh_memory();
        let instance = ptr::from_mut(self).cast::<c_void>();
        let vmctx = &mut *self.vmctx;
        vmctx.defined_funcs = self.defined_funcs.as_ptr();
        vmctx.imported_funcs = self.imported_funcs.as_ptr();
        vmctx.globals = self.global_ptrs.as_ptr();
        vmctx.type_ids = self.type_ids.as_ptr();
        vmctx.instance = instance;
        vmctx.helpers = &raw const RUNTIME_HELPERS;
    }

    /// Reloads [`VmCtx::mem_base`] / [`VmCtx::mem_size`] from memory 0. A memory borrowed
    /// elsewhere keeps the previous values (its base never moves and it never shrinks).
    pub fn refresh_memory(&mut self) {
        if let Some(memory) = self.memories.first() {
            if let Ok(memory) = memory.try_borrow() {
                self.vmctx.mem_base = memory.data_ptr();
                self.vmctx.mem_size = memory.size_bytes() as u64;
            }
        } else {
            self.vmctx.mem_base = ptr::null_mut();
            self.vmctx.mem_size = 0;
        }
    }

    /// Rebuilds every [`TableDesc`] from its table and repoints [`VmCtx::tables`]. A table
    /// borrowed elsewhere keeps its previous descriptor (its storage never moves and it
    /// never shrinks).
    pub fn refresh_tables(&mut self) {
        self.table_descs.resize(self.tables.len(), TableDesc::EMPTY);
        for (desc, table) in self.table_descs.iter_mut().zip(&self.tables) {
            if let Ok(table) = table.try_borrow() {
                *desc = table.as_desc();
            }
        }
        self.vmctx.tables = self.table_descs.as_ptr();
    }

    /// The raw funcref handle of function `func_idx` (imports included), if it exists.
    pub fn func_ref(&self, func_idx: u32) -> Option<u64> {
        self.func_refs.get(func_idx as usize).map(TableEntry::to_raw)
    }
}

/// The helper table every instance's [`VmCtx::helpers`] points at.
pub static RUNTIME_HELPERS: RuntimeHelpers = RuntimeHelpers {
    trap: wasm_raise_trap,
    memory_grow,
    memory_copy,
    memory_fill,
    memory_init,
    data_drop,
    table_grow,
    table_fill,
    table_copy,
    table_init,
    elem_drop,
    table_get,
    table_set,
    call_host,
    f32_ceil,
    f32_floor,
    f32_trunc,
    f32_nearest,
    f64_ceil,
    f64_floor,
    f64_trunc,
    f64_nearest,
    i32_popcnt,
    i64_popcnt,
    ref_func,
};

/// A helper's outcome: the value, or the trap to raise once everything is dropped. Both
/// arms are `Copy`, so holding it keeps the helper frame drop-free.
type HelperResult<T> = Result<T, (TrapCode, u32)>;

/// Trap raised by out-of-bounds memory accesses.
const MEMORY_OOB: (TrapCode, u32) = (TrapCode::MemoryOutOfBounds, 0);
/// Trap raised by out-of-bounds table accesses.
const TABLE_OOB: (TrapCode, u32) = (TrapCode::TableOutOfBounds, 0);
/// Trap raised by host failures without a more specific reason.
const HOST_ERROR: (TrapCode, u32) = (TrapCode::HostError, 0);

/// Returns the value of `result`, or raises its trap.
///
/// # Safety
/// The caller's frame owns nothing that needs dropping (see [`wasm_raise_trap`]).
unsafe fn finish<T: Copy>(result: HelperResult<T>) -> T {
    match result {
        Ok(value) => value,
        // SAFETY: `result` is `Copy` and the caller guarantees its frame needs no cleanup.
        Err((code, detail)) => unsafe { wasm_raise_trap(code.to_u32(), detail) },
    }
}

/// The runtime owning `vmctx`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`], and no other reference to
/// that runtime is used while the result is.
unsafe fn runtime<'a>(vmctx: *mut VmCtx) -> &'a mut InstanceRuntime {
    // SAFETY: the caller guarantees `instance` points to the live runtime and that this is
    // the only reference in use.
    unsafe { &mut *(*vmctx).instance.cast::<InstanceRuntime>() }
}

fn memory_of(rt: &InstanceRuntime, mem_idx: u32) -> HelperResult<&RefCell<LinearMemory>> {
    rt.memories
        .get(mem_idx as usize)
        .map(|memory| &**memory)
        .ok_or(MEMORY_OOB)
}

fn table_of(rt: &InstanceRuntime, table_idx: u32) -> HelperResult<&RefCell<Table>> {
    rt.tables
        .get(table_idx as usize)
        .map(|table| &**table)
        .ok_or(TABLE_OOB)
}

/// A memory or table already borrowed by the embedder cannot be used; this is a host
/// misuse, reported as a host error.
const BORROWED: (TrapCode, u32) = HOST_ERROR;

// ─────────────────────────────────────────────────────────────────────────────
// Memory helpers
// ─────────────────────────────────────────────────────────────────────────────

/// `memory.grow`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`].
unsafe extern "C" fn memory_grow(vmctx: *mut VmCtx, mem_idx: u32, delta: u32) -> i32 {
    // SAFETY: forwarded to the caller.
    let rt = unsafe { runtime(vmctx) };
    let Some(memory) = rt.memories.get(mem_idx as usize) else {
        return -1;
    };
    let Ok(mut memory) = memory.try_borrow_mut() else {
        return -1;
    };
    let prev = memory.grow(delta);
    drop(memory);
    if prev >= 0 && mem_idx == 0 {
        rt.refresh_memory();
    }
    prev
}

fn memory_copy_impl(
    rt: &InstanceRuntime,
    dst_mem: u32,
    src_mem: u32,
    dst: u32,
    src: u32,
    len: u32,
) -> HelperResult<()> {
    let oob = |_| MEMORY_OOB;
    let dst_cell = memory_of(rt, dst_mem)?;
    let src_cell = memory_of(rt, src_mem)?;
    let mut dst_memory = dst_cell.try_borrow_mut().map_err(|_| BORROWED)?;
    if ptr::eq(dst_cell, src_cell) {
        return dst_memory.copy(dst, src, len).map_err(oob);
    }
    let src_memory = src_cell.try_borrow().map_err(|_| BORROWED)?;
    let bytes = src_memory.read(src as usize, len as usize).map_err(oob)?;
    dst_memory.write(dst as usize, bytes).map_err(oob)
}

/// `memory.copy`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; called from AOT code.
unsafe extern "C" fn memory_copy(
    vmctx: *mut VmCtx,
    dst_mem: u32,
    src_mem: u32,
    dst: u32,
    src: u32,
    len: u32,
) {
    // SAFETY: forwarded to the caller.
    let result = memory_copy_impl(unsafe { runtime(vmctx) }, dst_mem, src_mem, dst, src, len);
    // SAFETY: `memory_copy_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

fn memory_fill_impl(rt: &InstanceRuntime, mem_idx: u32, dst: u32, val: u32, len: u32) -> HelperResult<()> {
    memory_of(rt, mem_idx)?
        .try_borrow_mut()
        .map_err(|_| BORROWED)?
        .fill(dst, val as u8, len)
        .map_err(|_| MEMORY_OOB)
}

/// `memory.fill`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; called from AOT code.
unsafe extern "C" fn memory_fill(vmctx: *mut VmCtx, mem_idx: u32, dst: u32, val: u32, len: u32) {
    // SAFETY: forwarded to the caller.
    let result = memory_fill_impl(unsafe { runtime(vmctx) }, mem_idx, dst, val, len);
    // SAFETY: `memory_fill_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

fn memory_init_impl(
    rt: &InstanceRuntime,
    data_idx: u32,
    mem_idx: u32,
    dst: u32,
    src: u32,
    len: u32,
) -> HelperResult<()> {
    let segment = rt
        .data_segments
        .get(data_idx as usize)
        .and_then(Option::as_deref)
        .unwrap_or_default();
    memory_of(rt, mem_idx)?
        .try_borrow_mut()
        .map_err(|_| BORROWED)?
        .init(dst, src, len, segment)
        .map_err(|_| MEMORY_OOB)
}

/// `memory.init`; a dropped segment is empty.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; called from AOT code.
unsafe extern "C" fn memory_init(
    vmctx: *mut VmCtx,
    data_idx: u32,
    mem_idx: u32,
    dst: u32,
    src: u32,
    len: u32,
) {
    // SAFETY: forwarded to the caller.
    let result = memory_init_impl(unsafe { runtime(vmctx) }, data_idx, mem_idx, dst, src, len);
    // SAFETY: `memory_init_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

/// `data.drop`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`].
unsafe extern "C" fn data_drop(vmctx: *mut VmCtx, data_idx: u32) {
    // SAFETY: forwarded to the caller.
    let rt = unsafe { runtime(vmctx) };
    if let Some(segment) = rt.data_segments.get_mut(data_idx as usize) {
        *segment = None;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Table helpers
// ─────────────────────────────────────────────────────────────────────────────

/// A slot of `table` holding the raw reference `raw`.
///
/// # Safety
/// A non-zero funcref `raw` is a live canonical funcref handle (AOT code only produces
/// those).
const unsafe fn entry_for(table: &Table, raw: u64) -> TableEntry {
    // SAFETY: forwarded to the caller.
    unsafe { TableEntry::from_raw(table.elem_type(), raw) }
}

/// `table.grow`; keeps the table's descriptor in sync.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; `init_val` is a valid raw
/// reference of the table's element type.
unsafe extern "C" fn table_grow(vmctx: *mut VmCtx, table_idx: u32, init_val: u64, delta: u32) -> i32 {
    // SAFETY: forwarded to the caller.
    let rt = unsafe { runtime(vmctx) };
    let Some(table) = rt.tables.get(table_idx as usize) else {
        return -1;
    };
    let Ok(mut table) = table.try_borrow_mut() else {
        return -1;
    };
    // SAFETY: forwarded to the caller.
    let init = unsafe { entry_for(&table, init_val) };
    let prev = table.grow(delta, init);
    if prev >= 0 {
        rt.retain_in(table_idx, &mut table);
    }
    drop(table);
    if prev >= 0 {
        rt.refresh_tables();
    }
    prev
}

/// # Safety
/// As [`entry_for`] for `val`.
unsafe fn table_fill_impl(rt: &InstanceRuntime, table_idx: u32, dst: u32, val: u64, len: u32) -> HelperResult<()> {
    let mut table = table_of(rt, table_idx)?.try_borrow_mut().map_err(|_| BORROWED)?;
    // SAFETY: forwarded to the caller.
    let val = unsafe { entry_for(&table, val) };
    table.fill(dst, val, len).map_err(|_| TABLE_OOB)?;
    rt.retain_in(table_idx, &mut table);
    Ok(())
}

/// `table.fill`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; `val` is a valid raw
/// reference of the table's element type; called from AOT code.
unsafe extern "C" fn table_fill(vmctx: *mut VmCtx, table_idx: u32, dst: u32, val: u64, len: u32) {
    // SAFETY: forwarded to the caller.
    let result = unsafe { table_fill_impl(runtime(vmctx), table_idx, dst, val, len) };
    // SAFETY: `table_fill_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

fn table_copy_impl(
    rt: &InstanceRuntime,
    dst_table: u32,
    src_table: u32,
    dst: u32,
    src: u32,
    len: u32,
) -> HelperResult<()> {
    let dst_cell = table_of(rt, dst_table)?;
    let src_cell = table_of(rt, src_table)?;
    // `Table::copy` borrows both cells; check up front so a host-held borrow traps instead of
    // panicking.
    if dst_cell.try_borrow_mut().is_err() || (!ptr::eq(dst_cell, src_cell) && src_cell.try_borrow().is_err()) {
        return Err(BORROWED);
    }
    Table::copy(dst_cell, dst, src_cell, src, len).map_err(|_| TABLE_OOB)?;
    rt.retain_in(dst_table, &mut dst_cell.borrow_mut());
    Ok(())
}

/// `table.copy`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; called from AOT code.
unsafe extern "C" fn table_copy(
    vmctx: *mut VmCtx,
    dst_table: u32,
    src_table: u32,
    dst: u32,
    src: u32,
    len: u32,
) {
    // SAFETY: forwarded to the caller.
    let result = table_copy_impl(unsafe { runtime(vmctx) }, dst_table, src_table, dst, src, len);
    // SAFETY: `table_copy_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

fn table_init_impl(
    rt: &InstanceRuntime,
    elem_idx: u32,
    table_idx: u32,
    dst: u32,
    src: u32,
    len: u32,
) -> HelperResult<()> {
    let segment = rt
        .elem_segments
        .get(elem_idx as usize)
        .and_then(Option::as_deref)
        .unwrap_or_default();
    let mut table = table_of(rt, table_idx)?.try_borrow_mut().map_err(|_| BORROWED)?;
    table.init(dst, src, len, segment).map_err(|_| TABLE_OOB)?;
    rt.retain_in(table_idx, &mut table);
    Ok(())
}

/// `table.init`; a dropped segment is empty.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; called from AOT code.
unsafe extern "C" fn table_init(
    vmctx: *mut VmCtx,
    elem_idx: u32,
    table_idx: u32,
    dst: u32,
    src: u32,
    len: u32,
) {
    // SAFETY: forwarded to the caller.
    let result = table_init_impl(unsafe { runtime(vmctx) }, elem_idx, table_idx, dst, src, len);
    // SAFETY: `table_init_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

/// `elem.drop`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`].
unsafe extern "C" fn elem_drop(vmctx: *mut VmCtx, elem_idx: u32) {
    // SAFETY: forwarded to the caller.
    let rt = unsafe { runtime(vmctx) };
    if let Some(segment) = rt.elem_segments.get_mut(elem_idx as usize) {
        *segment = None;
    }
}

fn table_get_impl(rt: &InstanceRuntime, table_idx: u32, idx: u32) -> HelperResult<u64> {
    let table = table_of(rt, table_idx)?.try_borrow().map_err(|_| BORROWED)?;
    table
        .get(idx)
        .map(|entry| entry.to_raw())
        .map_err(|_| TABLE_OOB)
}

/// `table.get`: the raw reference at `idx`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; called from AOT code.
unsafe extern "C" fn table_get(vmctx: *mut VmCtx, table_idx: u32, idx: u32) -> u64 {
    // SAFETY: forwarded to the caller.
    let result = table_get_impl(unsafe { runtime(vmctx) }, table_idx, idx);
    // SAFETY: `table_get_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe { finish(result) }
}

/// # Safety
/// As [`entry_for`] for `val`.
unsafe fn table_set_impl(rt: &InstanceRuntime, table_idx: u32, idx: u32, val: u64) -> HelperResult<()> {
    let mut table = table_of(rt, table_idx)?.try_borrow_mut().map_err(|_| BORROWED)?;
    // SAFETY: forwarded to the caller.
    let val = unsafe { entry_for(&table, val) };
    table.set(idx, val).map_err(|_| TABLE_OOB)?;
    rt.retain_in(table_idx, &mut table);
    Ok(())
}

/// `table.set`.
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`]; `val` is a valid raw
/// reference of the table's element type; called from AOT code.
unsafe extern "C" fn table_set(vmctx: *mut VmCtx, table_idx: u32, idx: u32, val: u64) {
    // SAFETY: forwarded to the caller.
    let result = unsafe { table_set_impl(runtime(vmctx), table_idx, idx, val) };
    // SAFETY: `table_set_impl` returned, dropping every guard; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

/// `ref.func`: the raw funcref of function `func_idx` (`0` if it does not exist, which
/// validation rules out).
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`].
unsafe extern "C" fn ref_func(vmctx: *mut VmCtx, func_idx: u32) -> u64 {
    // SAFETY: forwarded to the caller.
    unsafe { runtime(vmctx) }.func_ref(func_idx).unwrap_or(0)
}

// ─────────────────────────────────────────────────────────────────────────────
// Host calls
// ─────────────────────────────────────────────────────────────────────────────

/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`] and `args_and_results` is a
/// raw value array of `max(raw_words(params), raw_words(results))` words for host function
/// `host_idx`'s signature.
unsafe fn call_host_impl(vmctx: *mut VmCtx, host_idx: u32, args_and_results: *mut u64) -> HelperResult<()> {
    // Copy out what the call needs, then release the runtime: the host function may re-enter
    // `WebAssembly`, which takes its own references.
    let (entry, memory, host_state) = {
        // SAFETY: forwarded to the caller.
        let rt = unsafe { runtime(vmctx) };
        let entry = rt
            .host_funcs
            .get(host_idx as usize)
            .cloned()
            .ok_or(HOST_ERROR)?;
        (entry, rt.memories.first().cloned(), rt.vmctx.host_state)
    };
    let result_types = &entry.ty.results;
    let args = {
        let params = &entry.ty.params;
        // SAFETY: the caller guarantees `raw_words(params)` readable words.
        let words = unsafe { slice::from_raw_parts(args_and_results, raw_words(params)) };
        WasmVal::read_words(params, words)
    };
    let mut results: Vec<WasmVal> = result_types.iter().map(|&ty| WasmVal::default_for(ty)).collect();
    let outcome = {
        // Hand out memory 0 unless the embedder holds a borrow of it. No runtime code holds a
        // guard while the host function runs (helpers borrow only for their own duration).
        let memory_ref = match &memory {
            Some(cell) if cell.try_borrow_mut().is_ok() => {
                // SAFETY: no `Ref`/`RefMut` is outstanding (checked just before), and the
                // reference lives only for this call, during which the runtime takes no guard
                // on this memory except through a re-entrant call, which the host must not
                // make while holding references from `HostCaller` (see its docs).
                Some(unsafe { &mut *cell.as_ptr() })
            }
            _ => None,
        };
        let mut caller = HostCaller::new(memory_ref, host_state);
        (entry.callback)(&mut caller, args.as_slice(), results.as_mut_slice())
    };
    if let Err(failure) = outcome {
        return Err(failure.code_and_detail());
    }
    if results.iter().zip(result_types.iter()).any(|(value, &ty)| value.val_type() != ty) {
        return Err(HOST_ERROR);
    }
    // SAFETY: the caller guarantees `raw_words(results)` writable words, and no reference into
    // the buffer is live.
    let words = unsafe { slice::from_raw_parts_mut(args_and_results, raw_words(result_types)) };
    WasmVal::write_words(&results, words);
    drop(memory);
    // SAFETY: forwarded to the caller; the host function may have grown memories or tables.
    let rt = unsafe { runtime(vmctx) };
    rt.refresh_memory();
    rt.refresh_tables();
    Ok(())
}

/// Calls host function `host_idx` with the raw arguments in `args_and_results`, leaving its
/// raw results there; a failure traps (after every Rust value of the call is dropped).
///
/// # Safety
/// `vmctx` is the context of a live, synced [`InstanceRuntime`] and `args_and_results` is a
/// raw value array of `max(raw_words(params), raw_words(results))` words for the host
/// function's signature; called from AOT code.
unsafe extern "C" fn call_host(vmctx: *mut VmCtx, host_idx: u32, args_and_results: *mut u64) {
    // SAFETY: forwarded to the caller.
    let result = unsafe { call_host_impl(vmctx, host_idx, args_and_results) };
    // SAFETY: `call_host_impl` returned, dropping the entry, arguments, results and memory
    // handle; `result` is `Copy`.
    unsafe {
        finish(result);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Software math for baseline x86-64
// ─────────────────────────────────────────────────────────────────────────────

const extern "C" fn f32_ceil(x: f32) -> f32 {
    x.ceil()
}

const extern "C" fn f32_floor(x: f32) -> f32 {
    x.floor()
}

const extern "C" fn f32_trunc(x: f32) -> f32 {
    x.trunc()
}

const extern "C" fn f32_nearest(x: f32) -> f32 {
    x.round_ties_even()
}

const extern "C" fn f64_ceil(x: f64) -> f64 {
    x.ceil()
}

const extern "C" fn f64_floor(x: f64) -> f64 {
    x.floor()
}

const extern "C" fn f64_trunc(x: f64) -> f64 {
    x.trunc()
}

const extern "C" fn f64_nearest(x: f64) -> f64 {
    x.round_ties_even()
}

const extern "C" fn i32_popcnt(x: u32) -> u32 {
    x.count_ones()
}

const extern "C" fn i64_popcnt(x: u64) -> u64 {
    x.count_ones() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::vmctx::HostTrap;
    use crate::trap::enter_wasm;
    use crate::types::{FuncType, Limits, TableType, Trap, ValType};

    fn runtime_with(memory: Option<(u32, Option<u32>)>, table: Option<(u32, Option<u32>)>) -> Box<InstanceRuntime> {
        let mut rt = Box::new(InstanceRuntime::default());
        if let Some((min, max)) = memory {
            rt.memories.push(Rc::new(RefCell::new(LinearMemory::new(min, max).unwrap())));
        }
        if let Some((min, max)) = table {
            let ty = TableType {
                elem: ValType::FuncRef,
                limits: Limits { min, max },
            };
            rt.tables.push(Rc::new(RefCell::new(Table::new(ty).unwrap())));
        }
        rt.func_refs = vec![
            TableEntry {
                code_ptr: 0x1000 as *const u8,
                vmctx: ptr::null_mut(),
                type_id: 4,
                is_host: 0,
                extern_val: 0,
            };
            2
        ]
        .into_boxed_slice();
        rt.sync_vmctx();
        rt
    }

    fn vmctx_of(rt: &mut InstanceRuntime) -> *mut VmCtx {
        &raw mut *rt.vmctx
    }

    /// Runs `body(vmctx)` inside `enter_wasm`, as AOT code calling helpers would.
    fn run(rt: &mut InstanceRuntime, body: unsafe extern "C" fn(*mut VmCtx, *mut u64), args: &mut [u64]) -> Result<(), Trap> {
        let vmctx = vmctx_of(rt);
        // SAFETY: `rt` is boxed and synced; each test body uses at most `args.len()` slots.
        unsafe { enter_wasm(vmctx, body, args.as_mut_ptr()) }
    }

    #[test]
    fn sync_points_vmctx_at_runtime() {
        let mut rt = runtime_with(Some((1, Some(2))), Some((3, None)));
        let rt_ptr = ptr::from_mut(&mut *rt).cast::<c_void>();
        let vmctx = &*rt.vmctx;
        assert_eq!(vmctx.instance, rt_ptr);
        assert_eq!(vmctx.mem_size, 65_536);
        assert_eq!(vmctx.mem_base, rt.memories[0].borrow().data_ptr());
        assert!(ptr::eq(vmctx.helpers, &raw const RUNTIME_HELPERS));
        assert_eq!(vmctx.tables, rt.table_descs.as_ptr());
        assert_eq!(rt.table_descs[0].len, 3);
        let handle = rt.func_ref(1).unwrap();
        assert_eq!(handle, ptr::from_ref(&rt.func_refs[1]) as u64);
        assert_eq!(rt.func_ref(2), None);
    }

    unsafe extern "C" fn grow_memory(vmctx: *mut VmCtx, args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime; the test passes two slots.
        unsafe {
            *args = (RUNTIME_HELPERS.memory_grow)(vmctx, 0, 1) as u32 as u64;
            *args.add(1) = (RUNTIME_HELPERS.memory_grow)(vmctx, 0, 1) as u32 as u64;
        }
    }

    #[test]
    fn memory_grow_refreshes_vmctx() {
        let mut rt = runtime_with(Some((1, Some(2))), None);
        let mut args = [0u64; 2];
        run(&mut rt, grow_memory, &mut args).unwrap();
        assert_eq!(args, [1, u64::from(u32::MAX)]);
        assert_eq!(rt.vmctx.mem_size, 2 * 65_536);
        assert_eq!(rt.memories[0].borrow().size_pages(), 2);
    }

    unsafe extern "C" fn bulk_memory_ok(vmctx: *mut VmCtx, _args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime with one memory and data segment 0.
        unsafe {
            (RUNTIME_HELPERS.memory_fill)(vmctx, 0, 0, 0x1AB, 4);
            (RUNTIME_HELPERS.memory_copy)(vmctx, 0, 0, 2, 0, 4);
            (RUNTIME_HELPERS.memory_init)(vmctx, 0, 0, 10, 1, 2);
            (RUNTIME_HELPERS.data_drop)(vmctx, 0);
            // A dropped segment is empty: a zero-length init still succeeds.
            (RUNTIME_HELPERS.memory_init)(vmctx, 0, 0, 0, 0, 0);
        }
    }

    unsafe extern "C" fn fill_out_of_bounds(vmctx: *mut VmCtx, _args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime with one 1-page memory.
        unsafe {
            (RUNTIME_HELPERS.memory_fill)(vmctx, 0, 65_530, 7, 10);
        }
    }

    unsafe extern "C" fn init_dropped(vmctx: *mut VmCtx, _args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime whose data segment 0 was dropped.
        unsafe {
            (RUNTIME_HELPERS.memory_init)(vmctx, 0, 0, 0, 0, 1);
        }
    }

    #[test]
    fn bulk_memory_helpers() {
        let mut rt = runtime_with(Some((1, None)), None);
        rt.data_segments.push(Some(vec![5, 6, 7].into_boxed_slice()));
        run(&mut rt, bulk_memory_ok, &mut []).unwrap();
        {
            let memory = rt.memories[0].borrow();
            assert_eq!(memory.read(0, 6).unwrap(), &[0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB]);
            assert_eq!(memory.read(10, 2).unwrap(), &[6, 7]);
        }
        assert!(rt.data_segments[0].is_none());

        let trap = run(&mut rt, fill_out_of_bounds, &mut []).unwrap_err();
        assert_eq!(trap.code, TrapCode::MemoryOutOfBounds);
        assert_eq!(rt.memories[0].borrow().read(65_530, 1).unwrap(), &[0]);
        let trap = run(&mut rt, init_dropped, &mut []).unwrap_err();
        assert_eq!(trap.code, TrapCode::MemoryOutOfBounds);
        // The memory is not left borrowed by the trapped helpers.
        assert!(rt.memories[0].try_borrow_mut().is_ok());
    }

    unsafe extern "C" fn table_ops(vmctx: *mut VmCtx, args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime with one funcref table; the test passes
        // three slots, `args[0]` holding a funcref handle.
        unsafe {
            let handle = *args;
            *args.add(1) = (RUNTIME_HELPERS.table_grow)(vmctx, 0, handle, 2) as u32 as u64;
            (RUNTIME_HELPERS.table_set)(vmctx, 0, 0, handle);
            (RUNTIME_HELPERS.table_fill)(vmctx, 0, 1, 0, 1);
            (RUNTIME_HELPERS.table_copy)(vmctx, 0, 0, 1, 2, 1);
            *args.add(2) = (RUNTIME_HELPERS.table_get)(vmctx, 0, 1);
            (RUNTIME_HELPERS.table_init)(vmctx, 0, 0, 2, 0, 1);
            (RUNTIME_HELPERS.elem_drop)(vmctx, 0);
        }
    }

    unsafe extern "C" fn table_get_out_of_bounds(vmctx: *mut VmCtx, _args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime with one table.
        unsafe {
            (RUNTIME_HELPERS.table_get)(vmctx, 0, 100);
        }
    }

    #[test]
    fn table_helpers() {
        let mut rt = runtime_with(None, Some((1, Some(3))));
        let handle = rt.func_ref(0).unwrap();
        rt.elem_segments.push(Some(vec![TableEntry::NULL].into_boxed_slice()));
        let old_base = rt.table_descs[0].base;
        let mut args = [handle, 0, 0];
        run(&mut rt, table_ops, &mut args).unwrap();
        assert_eq!(args[1], 1);
        assert_eq!(args[2], handle);
        assert_eq!(rt.table_descs[0].len, 3);
        assert_eq!(rt.table_descs[0].base, old_base);
        {
            let table = rt.tables[0].borrow();
            let raw: Vec<u64> = table.entries().iter().map(TableEntry::to_raw).collect();
            assert_eq!(raw, [handle, handle, 0]);
            assert_eq!(table.get(0).unwrap().code_ptr, 0x1000 as *const u8);
            assert_eq!(table.get(0).unwrap().type_id, 4);
        }
        assert!(rt.elem_segments[0].is_none());
        let trap = run(&mut rt, table_get_out_of_bounds, &mut []).unwrap_err();
        assert_eq!(trap.code, TrapCode::TableOutOfBounds);
        // SAFETY: the runtime is synced.
        assert_eq!(unsafe { ref_func(vmctx_of(&mut rt), 1) }, rt.func_ref(1).unwrap());
    }

    unsafe extern "C" fn call_host_0(vmctx: *mut VmCtx, args: *mut u64) {
        // SAFETY: `vmctx` belongs to a synced runtime with host function 0; the test passes
        // enough slots for its signature.
        unsafe {
            (RUNTIME_HELPERS.call_host)(vmctx, 0, args);
        }
    }

    fn host(ty: FuncType, callback: impl Fn(&mut HostCaller<'_>, &[WasmVal], &mut [WasmVal]) -> Result<(), HostTrap> + 'static) -> Rc<HostFuncEntry> {
        Rc::new(HostFuncEntry {
            ty,
            callback: Box::new(callback),
        })
    }

    #[test]
    fn call_host_passes_values_and_memory() {
        let mut rt = runtime_with(Some((1, None)), None);
        rt.vmctx.host_state = 0x77 as *mut c_void;
        rt.host_funcs.push(host(
            FuncType::new(&[ValType::I32, ValType::F64], &[ValType::I64, ValType::F32, ValType::I32]),
            |caller, args, results| {
                assert_eq!(caller.host_state(), 0x77 as *mut c_void);
                let WasmVal::I32(a) = args[0] else { panic!("bad arg") };
                let WasmVal::F64(b) = args[1] else { panic!("bad arg") };
                let memory = caller.memory_mut().unwrap();
                memory.write_u32(0, 99).unwrap();
                assert_eq!(memory.grow(1), 1);
                results[0] = WasmVal::I64(i64::from(a) * 2);
                results[1] = WasmVal::F32(b as f32);
                Ok(())
            },
        ));
        let mut args = [(-3i32) as u32 as u64, 2.5f64.to_bits(), 0];
        run(&mut rt, call_host_0, &mut args).unwrap();
        assert_eq!(args[0], (-6i64) as u64);
        assert_eq!(args[1], u64::from(2.5f32.to_bits()));
        assert_eq!(args[2], 0);
        assert_eq!(rt.memories[0].borrow().read_u32(0).unwrap(), 99);
        // The host's `memory.grow` is visible to compiled code.
        assert_eq!(rt.vmctx.mem_size, 2 * 65_536);
    }

    #[test]
    fn call_host_failures_trap() {
        let mut rt = runtime_with(None, None);
        rt.host_funcs.push(host(FuncType::new(&[], &[]), |_, _, _| Err(HostTrap::ProcExit(42))));
        let trap = run(&mut rt, call_host_0, &mut []).unwrap_err();
        assert_eq!(trap.exit_code(), Some(42));
        assert!(Rc::strong_count(&rt.host_funcs[0]) == 1, "the entry clone was dropped");

        rt.host_funcs[0] = host(FuncType::new(&[], &[ValType::I32]), |caller, _, results| {
            assert!(caller.memory().is_none());
            results[0] = WasmVal::I64(1);
            Ok(())
        });
        let trap = run(&mut rt, call_host_0, &mut [0]).unwrap_err();
        assert_eq!(trap.code, TrapCode::HostError);

        rt.host_funcs[0] = host(FuncType::new(&[], &[]), |_, _, _| Err(HostTrap::from(TrapCode::Unreachable)));
        let trap = run(&mut rt, call_host_0, &mut []).unwrap_err();
        assert_eq!(trap.code, TrapCode::Unreachable);
    }

    #[test]
    fn software_math() {
        assert_eq!(f32_nearest(0.5), 0.0);
        assert_eq!(f32_nearest(1.5), 2.0);
        assert_eq!(f32_nearest(2.5), 2.0);
        assert!(f32_nearest(-0.5).is_sign_negative());
        assert_eq!(f64_nearest(-1.5), -2.0);
        assert_eq!(f64_nearest(2.5), 2.0);
        assert_eq!(f32_ceil(1.1), 2.0);
        assert_eq!(f32_floor(-1.1), -2.0);
        assert_eq!(f32_trunc(-1.9), -1.0);
        assert_eq!(f64_ceil(-0.5), -0.0);
        assert!(f64_ceil(-0.5).is_sign_negative());
        assert_eq!(f64_floor(1.9), 1.0);
        assert_eq!(f64_trunc(2.9), 2.0);
        assert!(f64_trunc(f64::NAN).is_nan());
        assert_eq!(i32_popcnt(u32::MAX), 32);
        assert_eq!(i32_popcnt(0x8000_0001), 2);
        assert_eq!(i64_popcnt(u64::MAX), 64);
        assert_eq!(i64_popcnt(0), 0);
    }
}
