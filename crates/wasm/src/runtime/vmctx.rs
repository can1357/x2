//! The ABI-frozen per-instance execution context ([`VmCtx`]) and the records it points at,
//! plus the run-time value and host-function types shared by the runtime and WASI.
//!
//! Every `#[repr(C)]` layout here is read by the arm64 and x86-64 AOT backends at fixed byte
//! offsets; the `OFF_*` constants name those offsets and `const` assertions pin them, so a
//! layout change fails to compile instead of miscompiling `WebAssembly` code.

use core::cell::Cell;
use core::ffi::c_void;
use core::mem::offset_of;
use core::ptr;

use crate::runtime::memory::LinearMemory;
use crate::types::{FuncType, Trap, TrapCode, ValType};

// ─────────────────────────────────────────────────────────────────────────────
// VmCtx
// ─────────────────────────────────────────────────────────────────────────────

/// Per-instance execution context pinned in a callee-saved register (`x19` / `r12`).
///
/// Field offsets are ABI-frozen (the `OFF_*` constants) and referenced by both AOT backends.
#[repr(C)]
#[derive(Debug)]
pub struct VmCtx {
    /// Offset 0: base of linear memory 0 (null or dangling when there is none). Cached in the
    /// pinned `MEM_BASE` register (`x20` / `r13`) and reloaded after `memory.grow` and calls.
    pub mem_base: *mut u8,
    /// Offset 8: current byte length of linear memory 0. Cached in the pinned `MEM_SIZE`
    /// register (`x21` / `r14`) and reloaded after `memory.grow` and calls.
    pub mem_size: u64,
    /// Offset 16: lowest stack pointer `WebAssembly` code may use; function prologues trap
    /// with [`TrapCode::StackOverflow`] below it. Set by [`crate::trap::enter_wasm`].
    pub stack_limit: usize,
    /// Offset 24: native entry address of each defined function.
    pub defined_funcs: *const *const u8,
    /// Offset 32: one [`ImportFunc`] per imported function.
    pub imported_funcs: *const ImportFunc,
    /// Offset 40: one pointer per global (imports first) to its 16-byte, 16-byte-aligned
    /// value cell: a `v128` fills it, every other type sits in its low bytes (see
    /// [`WasmVal::to_bits`]).
    pub globals: *const *mut u128,
    /// Offset 48: one [`TableDesc`] per table (imports first).
    pub tables: *const TableDesc,
    /// Offset 56: canonical signature id of each type-section entry, compared by
    /// `call_indirect` against [`TableEntry::type_id`].
    pub type_ids: *const u32,
    /// Offset 64: the owning `InstanceRuntime` (`crate::runtime::helpers::InstanceRuntime`),
    /// read by the `extern "C"` runtime helpers.
    pub instance: *mut c_void,
    /// Offset 72: the runtime helper table ([`RuntimeHelpers`]).
    pub helpers: *const RuntimeHelpers,
    /// Offset 80: opaque embedder state handed to host functions ([`HostCaller::host_state`]).
    pub host_state: *mut c_void,
}

impl VmCtx {
    /// A context with every pointer null and every size zero.
    pub const fn new() -> Self {
        Self {
            mem_base: ptr::null_mut(),
            mem_size: 0,
            stack_limit: 0,
            defined_funcs: ptr::null(),
            imported_funcs: ptr::null(),
            globals: ptr::null(),
            tables: ptr::null(),
            type_ids: ptr::null(),
            instance: ptr::null_mut(),
            helpers: ptr::null(),
            host_state: ptr::null_mut(),
        }
    }
}

impl Default for VmCtx {
    fn default() -> Self {
        Self::new()
    }
}

/// Byte offset of [`VmCtx::mem_base`].
pub const OFF_MEM_BASE: i32 = 0;
/// Byte offset of [`VmCtx::mem_size`].
pub const OFF_MEM_SIZE: i32 = 8;
/// Byte offset of [`VmCtx::stack_limit`].
pub const OFF_STACK_LIMIT: i32 = 16;
/// Byte offset of [`VmCtx::defined_funcs`].
pub const OFF_DEFINED_FUNCS: i32 = 24;
/// Byte offset of [`VmCtx::imported_funcs`].
pub const OFF_IMPORTED_FUNCS: i32 = 32;
/// Byte offset of [`VmCtx::globals`].
pub const OFF_GLOBALS: i32 = 40;
/// Byte offset of [`VmCtx::tables`].
pub const OFF_TABLES: i32 = 48;
/// Size and alignment of the value cell each [`VmCtx::globals`] pointer addresses.
pub const GLOBAL_CELL_SIZE: usize = 16;
/// Byte offset of [`VmCtx::type_ids`].
pub const OFF_TYPE_IDS: i32 = 56;
/// Byte offset of [`VmCtx::instance`].
pub const OFF_INSTANCE: i32 = 64;
/// Byte offset of [`VmCtx::helpers`].
pub const OFF_HELPERS: i32 = 72;
/// Byte offset of [`VmCtx::host_state`].
pub const OFF_HOST_STATE: i32 = 80;

const _: () = assert!(offset_of!(VmCtx, mem_base) == OFF_MEM_BASE as usize);
const _: () = assert!(offset_of!(VmCtx, mem_size) == OFF_MEM_SIZE as usize);
const _: () = assert!(offset_of!(VmCtx, stack_limit) == OFF_STACK_LIMIT as usize);
const _: () = assert!(offset_of!(VmCtx, defined_funcs) == OFF_DEFINED_FUNCS as usize);
const _: () = assert!(offset_of!(VmCtx, imported_funcs) == OFF_IMPORTED_FUNCS as usize);
const _: () = assert!(offset_of!(VmCtx, globals) == OFF_GLOBALS as usize);
const _: () = assert!(align_of::<Cell<u128>>() == GLOBAL_CELL_SIZE);
const _: () = assert!(size_of::<Cell<u128>>() == GLOBAL_CELL_SIZE);
const _: () = assert!(offset_of!(VmCtx, tables) == OFF_TABLES as usize);
const _: () = assert!(offset_of!(VmCtx, type_ids) == OFF_TYPE_IDS as usize);
const _: () = assert!(offset_of!(VmCtx, instance) == OFF_INSTANCE as usize);
const _: () = assert!(offset_of!(VmCtx, helpers) == OFF_HELPERS as usize);
const _: () = assert!(offset_of!(VmCtx, host_state) == OFF_HOST_STATE as usize);
const _: () = assert!(size_of::<VmCtx>() == 88);
// The entry trampolines load `MEM_BASE`/`MEM_SIZE` as one pair (`ldp x20, x21, [x19]`).
const _: () = assert!(OFF_MEM_SIZE == OFF_MEM_BASE + 8);

// ─────────────────────────────────────────────────────────────────────────────
// Tables
// ─────────────────────────────────────────────────────────────────────────────

/// One entry of [`VmCtx::tables`]: the live view of a table's elements.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TableDesc {
    /// First element. The storage never moves while the table lives (see
    /// `crate::runtime::table::Table`), so stale copies of this descriptor stay valid.
    pub base: *mut TableEntry,
    /// Current element count.
    pub len: u32,
    /// Maximum element count (`u32::MAX` when unbounded).
    pub max: u32,
}

impl TableDesc {
    /// A descriptor of an empty table with no storage.
    pub const EMPTY: Self = Self {
        base: ptr::null_mut(),
        len: 0,
        max: 0,
    };
}

/// Byte offset of [`TableDesc::base`].
pub const OFF_TABLE_DESC_BASE: i32 = 0;
/// Byte offset of [`TableDesc::len`].
pub const OFF_TABLE_DESC_LEN: i32 = 8;
/// Byte offset of [`TableDesc::max`].
pub const OFF_TABLE_DESC_MAX: i32 = 12;
/// Size of one [`TableDesc`] (index scale of [`VmCtx::tables`]).
pub const TABLE_DESC_SIZE: usize = 16;

const _: () = assert!(offset_of!(TableDesc, base) == OFF_TABLE_DESC_BASE as usize);
const _: () = assert!(offset_of!(TableDesc, len) == OFF_TABLE_DESC_LEN as usize);
const _: () = assert!(offset_of!(TableDesc, max) == OFF_TABLE_DESC_MAX as usize);
const _: () = assert!(size_of::<TableDesc>() == TABLE_DESC_SIZE);

/// One table slot, used for both `funcref` and `externref` tables (32 bytes, so indexing is
/// a single `lsl #5` / `shl 5`).
///
/// A reference's raw run-time value (its handle) is [`Self::extern_val`]; `0` is null.
/// - `externref`: only `extern_val` is meaningful (the embedder's handle).
/// - `funcref`: the handle is the address of the function's canonical record — a
///   `TableEntry` owned by the defining instance whose `extern_val` is its own address.
///   Every slot holding that function is a copy of the record, so `call_indirect` reads the
///   target straight from the slot and `table.get` returns `extern_val`.
#[repr(C, align(8))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TableEntry {
    /// Native entry of the target function (null for a null or `externref` slot).
    pub code_ptr: *const u8,
    /// The target function's [`VmCtx`] (enables cross-instance `call_indirect`).
    pub vmctx: *mut VmCtx,
    /// Canonical signature id compared by `call_indirect`.
    pub type_id: u32,
    /// 0 = internal `WebAssembly` calling convention, 1 = host function.
    pub is_host: u32,
    /// The reference's raw handle (see the type docs); `0` is null.
    pub extern_val: u64,
}

impl TableEntry {
    /// A null reference of either type.
    pub const NULL: Self = Self {
        code_ptr: ptr::null(),
        vmctx: ptr::null_mut(),
        type_id: 0,
        is_host: 0,
        extern_val: 0,
    };

    /// Whether this slot holds a null reference.
    pub const fn is_null(&self) -> bool {
        self.extern_val == 0
    }

    /// The raw run-time value of the reference in this slot (`0` for null).
    pub const fn to_raw(&self) -> u64 {
        self.extern_val
    }

    /// An `externref` slot holding `handle` (`0` is null).
    pub const fn externref(handle: u64) -> Self {
        Self {
            extern_val: handle,
            ..Self::NULL
        }
    }

    /// A `funcref` slot for the raw funcref `handle` (`0` is null).
    ///
    /// # Safety
    /// A non-zero `handle` is the address of a live canonical funcref record (see the type
    /// docs).
    pub const unsafe fn funcref(handle: u64) -> Self {
        if handle == 0 {
            return Self::NULL;
        }
        // SAFETY: the caller guarantees `handle` addresses a live, aligned `TableEntry`.
        let mut entry = unsafe { *(handle as usize as *const Self) };
        entry.extern_val = handle;
        entry
    }

    /// A slot of a table whose element type is `elem` holding the raw reference `raw`.
    ///
    /// # Safety
    /// As [`Self::funcref`] when `elem` is [`ValType::FuncRef`].
    pub const unsafe fn from_raw(elem: ValType, raw: u64) -> Self {
        match elem {
            // SAFETY: forwarded to the caller.
            ValType::FuncRef => unsafe { Self::funcref(raw) },
            _ => Self::externref(raw),
        }
    }
}

/// Byte offset of [`TableEntry::code_ptr`].
pub const OFF_TABLE_ENTRY_CODE_PTR: i32 = 0;
/// Byte offset of [`TableEntry::vmctx`].
pub const OFF_TABLE_ENTRY_VMCTX: i32 = 8;
/// Byte offset of [`TableEntry::type_id`].
pub const OFF_TABLE_ENTRY_TYPE_ID: i32 = 16;
/// Byte offset of [`TableEntry::is_host`].
pub const OFF_TABLE_ENTRY_IS_HOST: i32 = 20;
/// Byte offset of [`TableEntry::extern_val`].
pub const OFF_TABLE_ENTRY_EXTERN_VAL: i32 = 24;
/// Size of one [`TableEntry`].
pub const TABLE_ENTRY_SIZE: usize = 32;
/// `log2(TABLE_ENTRY_SIZE)`: the shift that scales a table index to a byte offset.
pub const TABLE_ENTRY_SHIFT: u32 = 5;

const _: () = assert!(offset_of!(TableEntry, code_ptr) == OFF_TABLE_ENTRY_CODE_PTR as usize);
const _: () = assert!(offset_of!(TableEntry, vmctx) == OFF_TABLE_ENTRY_VMCTX as usize);
const _: () = assert!(offset_of!(TableEntry, type_id) == OFF_TABLE_ENTRY_TYPE_ID as usize);
const _: () = assert!(offset_of!(TableEntry, is_host) == OFF_TABLE_ENTRY_IS_HOST as usize);
const _: () = assert!(offset_of!(TableEntry, extern_val) == OFF_TABLE_ENTRY_EXTERN_VAL as usize);
const _: () = assert!(size_of::<TableEntry>() == TABLE_ENTRY_SIZE);
const _: () = assert!(1 << TABLE_ENTRY_SHIFT == TABLE_ENTRY_SIZE);

// ─────────────────────────────────────────────────────────────────────────────
// Imported functions
// ─────────────────────────────────────────────────────────────────────────────

/// One entry of [`VmCtx::imported_funcs`].
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ImportFunc {
    /// Target native code (another instance's compiled function, or a host-call stub).
    pub code_ptr: *const u8,
    /// The target's [`VmCtx`] for a `WebAssembly` import, or host function data for a host
    /// import.
    pub callee_ctx: *mut c_void,
    /// Canonical signature id.
    pub type_id: u32,
    /// 0 = `WebAssembly` function (call with `callee_ctx` as its `VmCtx`), 1 = host function
    /// (call through [`RuntimeHelpers::call_host`]).
    pub is_host: u32,
}

/// Byte offset of [`ImportFunc::code_ptr`].
pub const OFF_IMPORT_CODE_PTR: i32 = 0;
/// Byte offset of [`ImportFunc::callee_ctx`].
pub const OFF_IMPORT_CALLEE_CTX: i32 = 8;
/// Byte offset of [`ImportFunc::type_id`].
pub const OFF_IMPORT_TYPE_ID: i32 = 16;
/// Byte offset of [`ImportFunc::is_host`].
pub const OFF_IMPORT_IS_HOST: i32 = 20;
/// Size of one [`ImportFunc`].
pub const IMPORT_FUNC_SIZE: usize = 24;

const _: () = assert!(offset_of!(ImportFunc, code_ptr) == OFF_IMPORT_CODE_PTR as usize);
const _: () = assert!(offset_of!(ImportFunc, callee_ctx) == OFF_IMPORT_CALLEE_CTX as usize);
const _: () = assert!(offset_of!(ImportFunc, type_id) == OFF_IMPORT_TYPE_ID as usize);
const _: () = assert!(offset_of!(ImportFunc, is_host) == OFF_IMPORT_IS_HOST as usize);
const _: () = assert!(size_of::<ImportFunc>() == IMPORT_FUNC_SIZE);

// ─────────────────────────────────────────────────────────────────────────────
// Runtime helpers
// ─────────────────────────────────────────────────────────────────────────────

/// The `extern "C"` runtime helpers AOT code calls through [`VmCtx::helpers`]; the one
/// instance is `crate::runtime::helpers::RUNTIME_HELPERS`.
///
/// Helpers that can trap never return in that case: they unwind to the innermost
/// [`crate::trap::enter_wasm`]. Indices and offsets are `u32` exactly as on the `WebAssembly`
/// operand stack.
#[repr(C)]
pub struct RuntimeHelpers {
    /// `trap(code, detail)`: raises a trap ([`crate::trap::wasm_raise_trap`]).
    pub trap: unsafe extern "C" fn(u32, u32) -> !,
    /// `memory_grow(vmctx, mem, delta) -> previous pages or -1`; refreshes `mem_base` /
    /// `mem_size`.
    pub memory_grow: unsafe extern "C" fn(*mut VmCtx, u32, u32) -> i32,
    /// `memory_copy(vmctx, dst_mem, src_mem, dst, src, len)`.
    pub memory_copy: unsafe extern "C" fn(*mut VmCtx, u32, u32, u32, u32, u32),
    /// `memory_fill(vmctx, mem, dst, val, len)`; the low byte of `val` is stored.
    pub memory_fill: unsafe extern "C" fn(*mut VmCtx, u32, u32, u32, u32),
    /// `memory_init(vmctx, data, mem, dst, src, len)`.
    pub memory_init: unsafe extern "C" fn(*mut VmCtx, u32, u32, u32, u32, u32),
    /// `data_drop(vmctx, data)`.
    pub data_drop: unsafe extern "C" fn(*mut VmCtx, u32),
    /// `table_grow(vmctx, table, init, delta) -> previous length or -1`.
    pub table_grow: unsafe extern "C" fn(*mut VmCtx, u32, u64, u32) -> i32,
    /// `table_fill(vmctx, table, dst, val, len)`.
    pub table_fill: unsafe extern "C" fn(*mut VmCtx, u32, u32, u64, u32),
    /// `table_copy(vmctx, dst_table, src_table, dst, src, len)`.
    pub table_copy: unsafe extern "C" fn(*mut VmCtx, u32, u32, u32, u32, u32),
    /// `table_init(vmctx, elem, table, dst, src, len)`.
    pub table_init: unsafe extern "C" fn(*mut VmCtx, u32, u32, u32, u32, u32),
    /// `elem_drop(vmctx, elem)`.
    pub elem_drop: unsafe extern "C" fn(*mut VmCtx, u32),
    /// `table_get(vmctx, table, idx) -> raw reference`.
    pub table_get: unsafe extern "C" fn(*mut VmCtx, u32, u32) -> u64,
    /// `table_set(vmctx, table, idx, raw reference)`.
    pub table_set: unsafe extern "C" fn(*mut VmCtx, u32, u32, u64),
    /// `call_host(vmctx, host_func, args_and_results)`: calls a host function with its
    /// arguments in the raw value array `args_and_results` (see [`WasmVal::read_words`]),
    /// leaving its results there in the same layout; the buffer holds
    /// `max(raw_words(params), raw_words(results))` words.
    pub call_host: unsafe extern "C" fn(*mut VmCtx, u32, *mut u64),
    /// `ceil` for `f32` (x86-64 without SSE4.1).
    pub f32_ceil: extern "C" fn(f32) -> f32,
    /// `floor` for `f32` (x86-64 without SSE4.1).
    pub f32_floor: extern "C" fn(f32) -> f32,
    /// `trunc` for `f32` (x86-64 without SSE4.1).
    pub f32_trunc: extern "C" fn(f32) -> f32,
    /// `nearest` (ties to even) for `f32` (x86-64 without SSE4.1).
    pub f32_nearest: extern "C" fn(f32) -> f32,
    /// `ceil` for `f64` (x86-64 without SSE4.1).
    pub f64_ceil: extern "C" fn(f64) -> f64,
    /// `floor` for `f64` (x86-64 without SSE4.1).
    pub f64_floor: extern "C" fn(f64) -> f64,
    /// `trunc` for `f64` (x86-64 without SSE4.1).
    pub f64_trunc: extern "C" fn(f64) -> f64,
    /// `nearest` (ties to even) for `f64` (x86-64 without SSE4.1).
    pub f64_nearest: extern "C" fn(f64) -> f64,
    /// `popcnt` for `i32` (x86-64 without POPCNT).
    pub i32_popcnt: extern "C" fn(u32) -> u32,
    /// `popcnt` for `i64` (x86-64 without POPCNT).
    pub i64_popcnt: extern "C" fn(u64) -> u64,
    /// `ref_func(vmctx, func) -> raw funcref`: the handle of function `func` (imports
    /// included) of the instance.
    pub ref_func: unsafe extern "C" fn(*mut VmCtx, u32) -> u64,
}

/// Byte offset of [`RuntimeHelpers::trap`].
pub const OFF_HELPER_TRAP: i32 = 0;
/// Byte offset of [`RuntimeHelpers::memory_grow`].
pub const OFF_HELPER_MEMORY_GROW: i32 = 8;
/// Byte offset of [`RuntimeHelpers::memory_copy`].
pub const OFF_HELPER_MEMORY_COPY: i32 = 16;
/// Byte offset of [`RuntimeHelpers::memory_fill`].
pub const OFF_HELPER_MEMORY_FILL: i32 = 24;
/// Byte offset of [`RuntimeHelpers::memory_init`].
pub const OFF_HELPER_MEMORY_INIT: i32 = 32;
/// Byte offset of [`RuntimeHelpers::data_drop`].
pub const OFF_HELPER_DATA_DROP: i32 = 40;
/// Byte offset of [`RuntimeHelpers::table_grow`].
pub const OFF_HELPER_TABLE_GROW: i32 = 48;
/// Byte offset of [`RuntimeHelpers::table_fill`].
pub const OFF_HELPER_TABLE_FILL: i32 = 56;
/// Byte offset of [`RuntimeHelpers::table_copy`].
pub const OFF_HELPER_TABLE_COPY: i32 = 64;
/// Byte offset of [`RuntimeHelpers::table_init`].
pub const OFF_HELPER_TABLE_INIT: i32 = 72;
/// Byte offset of [`RuntimeHelpers::elem_drop`].
pub const OFF_HELPER_ELEM_DROP: i32 = 80;
/// Byte offset of [`RuntimeHelpers::table_get`].
pub const OFF_HELPER_TABLE_GET: i32 = 88;
/// Byte offset of [`RuntimeHelpers::table_set`].
pub const OFF_HELPER_TABLE_SET: i32 = 96;
/// Byte offset of [`RuntimeHelpers::call_host`].
pub const OFF_HELPER_CALL_HOST: i32 = 104;
/// Byte offset of [`RuntimeHelpers::f32_ceil`].
pub const OFF_HELPER_F32_CEIL: i32 = 112;
/// Byte offset of [`RuntimeHelpers::f32_floor`].
pub const OFF_HELPER_F32_FLOOR: i32 = 120;
/// Byte offset of [`RuntimeHelpers::f32_trunc`].
pub const OFF_HELPER_F32_TRUNC: i32 = 128;
/// Byte offset of [`RuntimeHelpers::f32_nearest`].
pub const OFF_HELPER_F32_NEAREST: i32 = 136;
/// Byte offset of [`RuntimeHelpers::f64_ceil`].
pub const OFF_HELPER_F64_CEIL: i32 = 144;
/// Byte offset of [`RuntimeHelpers::f64_floor`].
pub const OFF_HELPER_F64_FLOOR: i32 = 152;
/// Byte offset of [`RuntimeHelpers::f64_trunc`].
pub const OFF_HELPER_F64_TRUNC: i32 = 160;
/// Byte offset of [`RuntimeHelpers::f64_nearest`].
pub const OFF_HELPER_F64_NEAREST: i32 = 168;
/// Byte offset of [`RuntimeHelpers::i32_popcnt`].
pub const OFF_HELPER_I32_POPCNT: i32 = 176;
/// Byte offset of [`RuntimeHelpers::i64_popcnt`].
pub const OFF_HELPER_I64_POPCNT: i32 = 184;
/// Byte offset of [`RuntimeHelpers::ref_func`].
pub const OFF_HELPER_REF_FUNC: i32 = 192;

const _: () = assert!(offset_of!(RuntimeHelpers, trap) == OFF_HELPER_TRAP as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, memory_grow) == OFF_HELPER_MEMORY_GROW as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, memory_copy) == OFF_HELPER_MEMORY_COPY as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, memory_fill) == OFF_HELPER_MEMORY_FILL as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, memory_init) == OFF_HELPER_MEMORY_INIT as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, data_drop) == OFF_HELPER_DATA_DROP as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, table_grow) == OFF_HELPER_TABLE_GROW as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, table_fill) == OFF_HELPER_TABLE_FILL as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, table_copy) == OFF_HELPER_TABLE_COPY as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, table_init) == OFF_HELPER_TABLE_INIT as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, elem_drop) == OFF_HELPER_ELEM_DROP as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, table_get) == OFF_HELPER_TABLE_GET as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, table_set) == OFF_HELPER_TABLE_SET as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, call_host) == OFF_HELPER_CALL_HOST as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f32_ceil) == OFF_HELPER_F32_CEIL as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f32_floor) == OFF_HELPER_F32_FLOOR as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f32_trunc) == OFF_HELPER_F32_TRUNC as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f32_nearest) == OFF_HELPER_F32_NEAREST as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f64_ceil) == OFF_HELPER_F64_CEIL as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f64_floor) == OFF_HELPER_F64_FLOOR as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f64_trunc) == OFF_HELPER_F64_TRUNC as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, f64_nearest) == OFF_HELPER_F64_NEAREST as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, i32_popcnt) == OFF_HELPER_I32_POPCNT as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, i64_popcnt) == OFF_HELPER_I64_POPCNT as usize);
const _: () = assert!(offset_of!(RuntimeHelpers, ref_func) == OFF_HELPER_REF_FUNC as usize);
const _: () = assert!(size_of::<RuntimeHelpers>() == 200);

// ─────────────────────────────────────────────────────────────────────────────
// Values and host functions
// ─────────────────────────────────────────────────────────────────────────────

/// A run-time `WebAssembly` value.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum WasmVal {
    /// An `i32`.
    I32(i32),
    /// An `i64`.
    I64(i64),
    /// An `f32`.
    F32(f32),
    /// An `f64`.
    F64(f64),
    /// A `funcref` handle (`None` is null).
    FuncRef(Option<u64>),
    /// An `externref` handle (`None` is null).
    ExternRef(Option<u64>),
    /// A `v128`: its 16 bytes in memory order, read as a little-endian integer.
    V128(u128),
}

impl WasmVal {
    /// Decodes the bit pattern of a value of type `ty` (a global cell's contents): `i32`/`f32`
    /// from the low 32 bits, `i64`/`f64` and references from the low 64 (`0` is null), a
    /// `v128` from all 128. Higher bits than the type uses are ignored.
    pub const fn from_bits(ty: ValType, bits: u128) -> Self {
        let low = low_word(bits);
        match ty {
            ValType::I32 => Self::I32(low as u32 as i32),
            ValType::I64 => Self::I64(low as i64),
            ValType::F32 => Self::F32(f32::from_bits(low as u32)),
            ValType::F64 => Self::F64(f64::from_bits(low)),
            ValType::FuncRef => Self::FuncRef(if low == 0 { None } else { Some(low) }),
            ValType::ExternRef => Self::ExternRef(if low == 0 { None } else { Some(low) }),
            ValType::V128 => Self::V128(bits),
        }
    }

    /// Encodes this value as the bit pattern [`Self::from_bits`] decodes: numbers
    /// zero-extended, null references as `0`. Its little-endian bytes are the global cell
    /// layout compiled code reads and writes at the cell address.
    pub const fn to_bits(self) -> u128 {
        match self {
            Self::I32(v) => v as u32 as u128,
            Self::I64(v) => v as u64 as u128,
            Self::F32(v) => v.to_bits() as u128,
            Self::F64(v) => v.to_bits() as u128,
            Self::FuncRef(r) | Self::ExternRef(r) => match r {
                Some(handle) => handle as u128,
                None => 0,
            },
            Self::V128(v) => v,
        }
    }

    /// Reads values of `types` from the raw value array `words`, the layout trampolines,
    /// `call_host` and stack arguments share: value `i` starts at word
    /// `raw_words(&types[..i])`; a `v128` takes two words, low word (bytes 0..8) first, every
    /// other value one word as [`Self::to_bits`] encodes it.
    ///
    /// # Panics
    /// When `words` is shorter than `raw_words(types)`.
    pub fn read_words(types: &[ValType], words: &[u64]) -> Vec<Self> {
        let mut at = 0;
        types
            .iter()
            .map(|&ty| {
                let bits = match ty {
                    ValType::V128 => u128::from(words[at]) | (u128::from(words[at + 1]) << 64),
                    _ => u128::from(words[at]),
                };
                at += ty.words();
                Self::from_bits(ty, bits)
            })
            .collect()
    }

    /// Writes `values` into the raw value array `words` in the layout
    /// [`Self::read_words`] reads.
    ///
    /// # Panics
    /// When `words` is shorter than the values' total [`ValType::words`].
    pub fn write_words(values: &[Self], words: &mut [u64]) {
        let mut at = 0;
        for value in values {
            let bits = value.to_bits();
            words[at] = low_word(bits);
            if let Self::V128(_) = value {
                words[at + 1] = low_word(bits >> 64);
            }
            at += value.val_type().words();
        }
    }

    /// The type of this value.
    pub const fn val_type(self) -> ValType {
        match self {
            Self::I32(_) => ValType::I32,
            Self::I64(_) => ValType::I64,
            Self::F32(_) => ValType::F32,
            Self::F64(_) => ValType::F64,
            Self::FuncRef(_) => ValType::FuncRef,
            Self::ExternRef(_) => ValType::ExternRef,
            Self::V128(_) => ValType::V128,
        }
    }

    /// The default (zero or null) value of `ty`.
    pub const fn default_for(ty: ValType) -> Self {
        Self::from_bits(ty, 0)
    }
}

/// The low 64 bits of a value's bit pattern: the whole of any non-`v128` value, and the word
/// a reference handle is stored as.
pub(crate) const fn low_word(bits: u128) -> u64 {
    bits as u64
}

/// Why a host function failed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum HostTrap {
    /// Trap with this reason.
    Trap(Trap),
    /// The host failed (for example a Python exception is now pending); traps with
    /// [`TrapCode::HostError`].
    HostError,
    /// WASI `proc_exit` with this exit code; traps with [`TrapCode::ProcExit`].
    ProcExit(u32),
}

impl HostTrap {
    /// The raw trap `(code, detail)` this failure raises.
    pub const fn code_and_detail(&self) -> (TrapCode, u32) {
        match self {
            Self::Trap(trap) => (trap.code, trap.detail),
            Self::HostError => (TrapCode::HostError, 0),
            Self::ProcExit(code) => (TrapCode::ProcExit, *code),
        }
    }

    /// The trap this failure raises.
    pub fn into_trap(self) -> Trap {
        match self {
            Self::Trap(trap) => trap,
            Self::HostError => Trap::new(TrapCode::HostError),
            Self::ProcExit(code) => Trap::with_detail(TrapCode::ProcExit, code),
        }
    }
}

impl From<Trap> for HostTrap {
    fn from(trap: Trap) -> Self {
        Self::Trap(trap)
    }
}

impl From<TrapCode> for HostTrap {
    fn from(code: TrapCode) -> Self {
        Self::Trap(Trap::new(code))
    }
}

/// What a host function sees of its calling instance.
///
/// References obtained from it must be dropped before the host function re-enters
/// `WebAssembly`, which may grow the memory.
pub struct HostCaller<'a> {
    memory: Option<&'a mut LinearMemory>,
    host_state: *mut c_void,
}

impl<'a> HostCaller<'a> {
    /// A caller exposing `memory` (the instance's memory 0, if any) and the embedder's
    /// `host_state`.
    pub const fn new(memory: Option<&'a mut LinearMemory>, host_state: *mut c_void) -> Self {
        Self { memory, host_state }
    }

    /// The calling instance's memory 0, if it has one.
    pub fn memory(&self) -> Option<&LinearMemory> {
        self.memory.as_deref()
    }

    /// The calling instance's memory 0, mutably, if it has one.
    pub fn memory_mut(&mut self) -> Option<&mut LinearMemory> {
        self.memory.as_deref_mut()
    }

    /// The embedder state of the current call ([`VmCtx::host_state`]).
    pub const fn host_state(&self) -> *mut c_void {
        self.host_state
    }
}

/// A host function: reads `args`, writes `results` (pre-filled with defaults of the
/// signature's result types), or fails.
pub type HostCallback =
    Box<dyn Fn(&mut HostCaller<'_>, &[WasmVal], &mut [WasmVal]) -> Result<(), HostTrap>>;

/// A host function together with its signature.
pub struct HostFuncEntry {
    /// The signature `WebAssembly` calls it with.
    pub ty: FuncType,
    /// The implementation.
    pub callback: HostCallback,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_val_bits_round_trip() {
        let v128 = 0x0F0E_0D0C_0B0A_0908_0706_0504_0302_0100;
        let cases = [
            (ValType::I32, WasmVal::I32(-1), 0xFFFF_FFFF),
            (ValType::I64, WasmVal::I64(-2), u128::from(u64::MAX - 1)),
            (ValType::F32, WasmVal::F32(1.5), u128::from(1.5f32.to_bits())),
            (ValType::F64, WasmVal::F64(-0.25), u128::from((-0.25f64).to_bits())),
            (ValType::FuncRef, WasmVal::FuncRef(None), 0),
            (ValType::FuncRef, WasmVal::FuncRef(Some(0x1000)), 0x1000),
            (ValType::ExternRef, WasmVal::ExternRef(Some(7)), 7),
            (ValType::V128, WasmVal::V128(v128), v128),
        ];
        for (ty, val, bits) in cases {
            assert_eq!(val.to_bits(), bits);
            assert_eq!(WasmVal::from_bits(ty, bits), val);
            assert_eq!(val.val_type(), ty);
        }
        // Bits above the type's width are ignored.
        assert_eq!(WasmVal::from_bits(ValType::I32, 0xDEAD_0000_0005), WasmVal::I32(5));
        assert_eq!(WasmVal::from_bits(ValType::I64, u128::MAX), WasmVal::I64(-1));
        assert_eq!(WasmVal::default_for(ValType::F64), WasmVal::F64(0.0));
        assert_eq!(WasmVal::default_for(ValType::ExternRef), WasmVal::ExternRef(None));
        assert_eq!(WasmVal::default_for(ValType::V128), WasmVal::V128(0));
    }

    #[test]
    fn raw_words_put_v128_low_word_first() {
        let types = [ValType::I32, ValType::V128, ValType::F64, ValType::V128, ValType::ExternRef];
        let values = [
            WasmVal::I32(-3),
            WasmVal::V128(0x1111_2222_3333_4444_5555_6666_7777_8888),
            WasmVal::F64(2.5),
            WasmVal::V128(u128::MAX - 1),
            WasmVal::ExternRef(Some(9)),
        ];
        let mut words = [0u64; 7];
        WasmVal::write_words(&values, &mut words);
        assert_eq!(
            words,
            [
                0xFFFF_FFFD,
                0x5555_6666_7777_8888,
                0x1111_2222_3333_4444,
                2.5f64.to_bits(),
                u64::MAX - 1,
                u64::MAX,
                9,
            ]
        );
        assert_eq!(WasmVal::read_words(&types, &words), values);
        assert_eq!(crate::types::raw_words(&types), words.len());
    }

    #[test]
    fn funcref_entries_copy_the_canonical_record() {
        let mut record = TableEntry {
            code_ptr: 0x4000 as *const u8,
            vmctx: 0x5000 as *mut VmCtx,
            type_id: 3,
            is_host: 0,
            extern_val: 0,
        };
        record.extern_val = ptr::from_ref(&record) as u64;
        let handle = record.to_raw();
        // SAFETY: `handle` is the address of `record`, alive for this call.
        let slot = unsafe { TableEntry::from_raw(ValType::FuncRef, handle) };
        assert_eq!(slot, record);
        // SAFETY: a null handle is never dereferenced.
        assert!(unsafe { TableEntry::from_raw(ValType::FuncRef, 0) }.is_null());
        let ext = TableEntry::externref(9);
        assert_eq!(ext.to_raw(), 9);
        assert!(ext.code_ptr.is_null());
    }

    #[test]
    fn host_trap_codes() {
        assert_eq!(HostTrap::HostError.code_and_detail(), (TrapCode::HostError, 0));
        assert_eq!(HostTrap::ProcExit(42).into_trap().exit_code(), Some(42));
        let trap = HostTrap::from(TrapCode::Unreachable);
        assert_eq!(trap.code_and_detail(), (TrapCode::Unreachable, 0));
    }
}
