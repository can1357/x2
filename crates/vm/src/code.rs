//! The `code` object family (PLAN.md §2.6 "Code object") and its materialisation from a
//! compiler [`CodeUnit`] (codegen.md §1.3, §1.4); [`to_unit`] goes back (`marshal`).
//!
//! # Layout
//!
//! A [`Code`] is a fixed-size heap object whose tables live in two blocks it owns, each one
//! exact-size allocation ([`build_block`], [`materialise`]); its `Table` fields are views:
//!
//! - **The block**, allocated at load, holds everything that exists from the start:
//!   - the **K block**: [`KBlockHeader`] (eight words) followed by the constants. `KBASE`
//!     points at `K[0]`, so the fixed negative slots are `kbase[-8]` the hot-counter slot
//!     mask and the function-entry counter, `kbase[-7]` the hot loop slots, `kbase[-6]` the
//!     code object itself, `kbase[-5]` the attribute-site array, `[-4]` global sites, `[-3]`
//!     call sites, `[-2]` item sites, `[-1]` iterator sites. A handler reaches its code and
//!     every cache from the `kbase` register with one or two loads.
//!   - `canon`: the canonical instruction words, immutable after loading. The verifier, the
//!     disassembler, a cache file and a future JIT read these (§2.10 item 1).
//!   - `words`: the execution copy the drivers run. Quickening (Phase 6) rewrites only the
//!     opcode byte of a first word, within its family. Every PC the interpreter stores (frame
//!     `ret` words, `th.pc`, generator resume points) points into this copy; [`Code::pc_of`]
//!     turns such a pointer into the word offset the tables use. Until the code first runs,
//!     word 0 holds [`LAZY_ENTRY`] instead of `ENTER`.
//!   - the position table, the exception table, the cells, the slot names, `loops`
//!     (loop-header PCs), the live tops, `hot` (the `u16` loop slots, one per loop header,
//!     addressed by the header's address; the function-entry counter lives in the K block
//!     header: [`crate::hot`]) and the **site descriptors** (the name of each attribute and
//!     global site, the `KwNames` constant of each call site, the purpose of each iterator
//!     site, the number of subscript sites).
//! - **The cache arrays**, the five per-kind inline-cache record arrays indexed by an
//!   instruction's site operand, in a second block created the first time the code runs
//!   ([`materialise`], reached through [`LAZY_ENTRY`]): most functions of an imported module
//!   never run. Each record has an immutable part copied from the descriptors (the interned
//!   name, the `CALL_KW` names tuple, the iterator site kind) and a mutable part (`guard`,
//!   `aux`, `cached`) for the Phase 6 guards. Records may hold object pointers in `cached`;
//!   the code traces those not guarded by a type or class version (a version-guarded plan's
//!   objects are reachable from its live type while the version matches, so a site never
//!   keeps a class alive). Before the first run the site accessors are empty and the K block
//!   header's cache pointers are null; the descriptor accessors ([`Code::attr_name`] & co.)
//!   always work.

//! # Python-visible attributes (for the builtins engineers)
//!
//! The builtins crate installs the `code` type's methods with
//! [`VmThread::install_methods`]. They read this module's accessors:
//!
//! | Attribute | Source |
//! |---|---|
//! | `co_name`, `co_qualname`, `co_filename` | [`Code::name`], [`Code::qualname`], [`Code::filename`] |
//! | `co_firstlineno` | [`Code::first_line`] |
//! | `co_flags` | [`Code::flags`] (CPython bit values, plus `CO_ITERABLE_COROUTINE` once `types.coroutine` set it) |
//! | `co_argcount`, `co_posonlyargcount`, `co_kwonlyargcount` | [`Code::argcount`], [`Code::posonly`], [`Code::kwonly`] |
//! | `co_varnames` | names of the parameter slots then the other local slots: [`Code::slot_names`] from [`Code::param_base`], skipping slots that hold `Slot` cells |
//! | `co_cellvars`, `co_freevars` | names of the `Slot` / `Closure` entries of [`Code::cells`] |
//! | `co_nlocals` | `len(co_varnames)` |
//! | `co_names` | the names of the attribute and global sites, deduplicated, in first-use order |
//! | `co_consts` | [`Code::consts`] with runtime-private entries (function specs, class patterns) left out |
//! | `co_stacksize` | [`Code::framesize`] |
//! | `co_code` | `bytes` of the little-endian canonical words ([`Code::canon`]) |
//! | `co_lines()`, `co_positions()` | [`Code::positions`] runs, per instruction |
//! | `__repr__` | `<code object NAME at 0x…, file "FILE", line N>` |
//!
//! Code objects compare and hash by identity.

use core::cell::Cell;
use core::fmt::Write;
use core::ptr::{NonNull, null, null_mut};
use core::slice;

use abi::{GcHeader, Ins, ObjKind, Op, St, Thread, Value};
use compiler::{
    CallSite, CellDesc, CodeFlags, CodeUnit, ConstIdx, Constant, ExceptionEntry, FunctionInputs,
    FunctionSpec, Int, Intrinsic, IterSite, LiveCode, LiveSets, Location, NameIdx, PositionEntry,
};
use frontend::ast::PyString;
use gc::Tracer;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, ValueCell, bytes, call,
    complex, int, intern, release_buffer, slice as slice_object, string, unit_to_abi,
};

pub mod listing;
mod unit;

pub use unit::to_unit;

use crate::hot;
use crate::jit_api::EntrySlot;
use crate::quicken::DISABLED;
use crate::scratch::rooted;
use crate::state::{Quicken, VmThread};

/// `co_flags` bit `types.coroutine` sets at run time (CPython's `CO_ITERABLE_COROUTINE`).
pub const CO_ITERABLE_COROUTINE: u32 = 0x100;

/// [`Code::docstring_index`] of code without a docstring.
pub const NO_DOCSTRING: u32 = u32::MAX;

/// `Code::locals_slot` of optimized code (stored form).
const NO_LOCALS_SLOT: u32 = u32::MAX;

/// Words of [`KBlockHeader`], below `K[0]`.
pub const KBLOCK_HEADER_WORDS: usize = 9;

/// The K-block slot of the baseline tier's code record, relative to `KBASE`.
pub const KBASE_BASELINE_SLOT: isize = -9;

/// The fixed negative slots of the K block (PLAN.md §2.6): `kbase[-9] .. kbase[-1]`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KBlockHeader {
    /// `kbase[-9]`: the baseline tier's record of this code's machine code
    /// (docs/design/baseline-tier.md §3), null when it has none; untraced, never copied.
    pub baseline: *const u8,
    /// `kbase[-8]`, low half: the loop-slot mask of the hot counters (number of loop slots
    /// minus one).
    pub hot_mask: u32,
    /// `kbase[-8]`, bits 32..48: the function-entry hot counter ([`crate::hot`]).
    pub hot_entry: u16,
    /// `kbase[-8]`, bits 48..64: zero, reserved.
    pub hot_spare: u16,
    /// `kbase[-7]`: the first loop slot of the hot counters ([`crate::hot`]).
    pub hot: *mut u16,
    /// `kbase[-6]`: the code object itself (an `Obj` value).
    pub code: Value,
    /// `kbase[-5]`: attribute sites.
    pub attr: *mut AttrCache,
    /// `kbase[-4]`: global sites.
    pub global: *mut GlobalCache,
    /// `kbase[-3]`: call sites.
    pub call: *mut CallCache,
    /// `kbase[-2]`: item sites.
    pub item: *mut ItemCache,
    /// `kbase[-1]`: iterator sites.
    pub iter: *mut IterCache,
}

const _: () = assert!(size_of::<KBlockHeader>() == KBLOCK_HEADER_WORDS * size_of::<Value>());

/// Quickening state of one site (docs/contracts/caches.md §4), shared by every record kind.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SiteState {
    /// Executions of the canonical form until the next specialisation attempt (0: attempt
    /// now), or [`crate::quicken::SPECIALISED`] / [`crate::quicken::DISABLED`].
    pub counter: u16,
    /// While specialised: guard misses since the specialisation. While generic: failed
    /// specialisation attempts.
    pub misses: u8,
    /// Specialisations so far.
    pub respecs: u8,
}

impl SiteState {
    /// A cold site: attempts at its first execution, or never under `--no-quicken`.
    const fn cold(mode: Quicken) -> Self {
        Self {
            counter: if matches!(mode, Quicken::Off) {
                DISABLED
            } else {
                0
            },
            misses: 0,
            respecs: 0,
        }
    }
}

impl AttrCache {
    /// A cold site for `name`.
    const fn new(name: Value, state: SiteState) -> Self {
        Self {
            name,
            state,
            type_version: 0,
            index: 0,
            aux_version: 0,
            cached: Value::NONE,
            form: 0,
            type_addr: 0,
            poly: null_mut(),
        }
    }
}

impl GlobalCache {
    /// A cold site for `name`.
    const fn new(name: Value, state: SiteState) -> Self {
        Self {
            name,
            state,
            globals_version: 0,
            builtins_version: 0,
            slot: null(),
        }
    }
}

impl CallCache {
    /// A cold site with keyword names `kwnames`.
    const fn new(kwnames: Value, state: SiteState) -> Self {
        Self {
            kwnames,
            state,
            version: 0,
            aux: 0,
            cached: Value::NONE,
            class_version: 0,
            init: Value::NONE,
            perm: [0; 8],
            construct: None,
            weak: false,
        }
    }
}

/// An attribute site (`LOAD_ATTR`, `STORE_ATTR`, `DELETE_ATTR`, `LOAD_METHOD` and their
/// quickened forms).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AttrCache {
    /// The interned attribute name (immutable).
    pub name: Value,
    /// Quickening state.
    pub state: SiteState,
    /// Guard: the receiver's type version (0 never matches).
    pub type_version: u32,
    /// Inline-value index, field index, `NoDict` field (`u32::MAX`: none), or module entry
    /// index, by form.
    pub index: u32,
    /// A second version: a user descriptor class's, a class's (`LOAD_ATTR_CLASS`), or a
    /// module namespace's `keys_version`. Field plans (`LOAD_ATTR_SLOT`, `STORE_ATTR_SLOT`):
    /// 1 for an `Instance`-family receiver (unchecked field access), 0 otherwise.
    pub aux_version: u32,
    /// The method function or class attribute value; `None` when empty. Untraced while
    /// `type_version` guards it (read only after the guard matched the live receiver).
    pub cached: Value,
    /// The opcode byte of the last monomorphic plan written here (0: none), so a later
    /// specialisation for another type can keep it as a `LOAD_ATTR_POLY` entry.
    pub form: u8,
    /// The address of the receiver type the last load plan was written for (compared, never
    /// dereferenced: a re-specialisation for the same type replaces its entry, ADR 0018).
    pub type_addr: usize,
    /// `LOAD_ATTR_POLY`'s entries, allocated at the site's first polymorphic specialisation
    /// and released with the code; null before.
    pub poly: *mut PolyAttr,
}

/// The number of receiver types a `LOAD_ATTR_POLY` or `LOAD_METHOD_POLY` site serves.
pub const POLY_WAYS: usize = 4;

/// One `LOAD_ATTR_POLY` or `LOAD_METHOD_POLY` entry: a monomorphic plan for receivers whose
/// type version is `type_version`.
///
/// Attribute loads: `LOAD_ATTR_SLOT` (`aux_version` 1 for an
/// `Instance`-family receiver, whose field access is unchecked; 0 otherwise),
/// `LOAD_ATTR_DICT` or an instance `LOAD_ATTR_CLASS`. Method loads: form `LOAD_METHOD_FUNC`,
/// `cached` the function, `index` the receiver's `NoDict` field or `u32::MAX`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PolyEntry {
    /// The receiver type's address (identity only; see [`AttrCache::type_addr`]).
    pub type_addr: usize,
    /// Guard: the receiver's type version.
    pub type_version: u32,
    /// The plan's `index` (see [`AttrCache::index`]).
    pub index: u32,
    /// The plan's `aux_version` (see [`AttrCache::aux_version`]).
    pub aux_version: u32,
    /// The plan's form, as an opcode byte.
    pub form: u8,
    /// The plan's `cached` value; untraced like [`AttrCache::cached`] (its `type_version`
    /// guards it).
    pub cached: Value,
}

/// The entries of a `LOAD_ATTR_POLY` or `LOAD_METHOD_POLY` site: the first `len` are in use.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PolyAttr {
    /// Entries in use.
    pub len: u32,
    /// The entries.
    pub entries: [PolyEntry; POLY_WAYS],
}

/// A global site (`LOAD_GLOBAL`, `STORE_GLOBAL`, `DELETE_GLOBAL`, `LOAD_BUILD_CLASS`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GlobalCache {
    /// The interned global name (immutable).
    pub name: Value,
    /// Quickening state.
    pub state: SiteState,
    /// Guard: the globals dict's `keys_version` (0 never matches).
    pub globals_version: u32,
    /// Guard when the name lives in builtins: the builtins dict's `keys_version`; 0 when it
    /// lives in globals.
    pub builtins_version: u32,
    /// The address of the name's entry value in the dict that holds it (`dict::value_slot`),
    /// valid while the guards hold.
    pub slot: *const Value,
}

/// A call site (`CALL`, `CALL_KW`, `CALL_METHOD`, `CALL_EX` and their quickened forms).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CallCache {
    /// `CALL_KW`: the exact tuple of interned keyword names; `None` otherwise (immutable).
    pub kwnames: Value,
    /// Quickening state.
    pub state: SiteState,
    /// Guard: the cached function's `Function.version` (0 never matches), the metatype's
    /// version for class calls, or the receiver's exact type version for `CALL_METHOD_NATIVE`.
    pub version: u32,
    /// The calls slice's kind word.
    pub aux: u32,
    /// The cached callee (function, native function or class object); `None` when empty.
    /// Untraced when [`Self::weak`].
    pub cached: Value,
    /// Class calls: the class's `Type.version` (0 when cold).
    pub class_version: u32,
    /// Class calls: the Python `__init__` the class call runs (`CONT_INIT`); `None` when cold.
    /// Untraced when [`Self::weak`]: read only after the class guard matched.
    pub init: Value,
    /// `CALL_KW_PY_EXACT`: the parameter slot of each keyword value, in keyword order (one
    /// byte per keyword, at most 8).
    pub perm: [u8; 8],
    /// `CALL_BUILTIN_TYPE`: the cached class's direct native constructor; `None` when cold.
    pub construct: Option<objects::typeops::DirectConstruct>,
    /// The plan holds `cached` and `init` weakly (untraced): a class plan, or a Python-function
    /// plan, whose every use first proves them live through a guard on the live callee (its
    /// identity and `Function.version`, a bound method's function, or a live type's version;
    /// versions are never reused). Native-function plans hold their callee strongly.
    pub weak: bool,
}

/// A subscript site (`GET_ITEM`, `SET_ITEM`, `DEL_ITEM`, `GET_ITEM_K`, `SET_ITEM_K`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ItemCache {
    /// Quickening state.
    pub state: SiteState,
    /// For a `GET_ITEM`/`SET_ITEM` right after a narrow `BUILD_SLICE` keyed by it: whether
    /// that slice register is dead after the subscript (memoised by the slice fusion in
    /// `ops::data::containers`; 0 until decided). Unused otherwise.
    pub aux: u32,
}

/// An iterator site (`GET_ITER`, `ITER_NEXT`, `GET_AITER`, `AITER_NEXT`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IterCache {
    /// What the site iterates for (`for`, `async for`, `yield from`; immutable).
    pub site: IterSite,
    /// For an `ITER_NEXT_NATIVE` site: whether its item register is a dead temporary after
    /// the `UNPACK` at the loop body (memoised by `ops::iter_cached`; 0 until decided, 1 dead,
    /// 2 live).
    pub fusion: u8,
    /// Quickening state.
    pub state: SiteState,
}

/// An out-of-line array owned by a code object; null and empty until filled.
#[repr(C)]
#[derive(Debug)]
pub struct Table<T> {
    ptr: Cell<*mut T>,
    len: Cell<u32>,
}

impl<T: Copy> Table<T> {
    /// Writes `len` elements from `items` at byte `offset` of a block its code owns
    /// ([`Planner`]) and publishes them.
    ///
    /// # Safety
    /// `block + offset` is aligned for `T` and has room for `len` elements inside a live
    /// block of the owning code; `items` yields at least `len` elements; `len` fits `u32`
    /// (the planner checked).
    unsafe fn place(
        &self,
        block: *mut u8,
        offset: usize,
        len: usize,
        items: impl IntoIterator<Item = T>,
    ) {
        // SAFETY: caller contract.
        let first = unsafe { block.add(offset) }.cast::<T>();
        for (index, item) in items.into_iter().take(len).enumerate() {
            // SAFETY: caller contract: `index < len`.
            unsafe { first.add(index).write(item) };
        }
        self.ptr.set(first);
        self.len.set(len as u32);
    }

    /// The elements.
    #[inline]
    pub const fn as_slice(&self) -> &[T] {
        let ptr = self.ptr.get();
        if ptr.is_null() {
            return &[];
        }
        // SAFETY: a published buffer holds `len` initialised elements and lives as long as
        // its owner, which `self` borrows.
        unsafe { slice::from_raw_parts(ptr, self.len.get() as usize) }
    }

    /// The first element, for in-place updates (caches, counters).
    #[inline(always)]
    pub const fn as_ptr(&self) -> *mut T {
        self.ptr.get()
    }

    /// Number of elements.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.len.get() as usize
    }

    /// True when empty.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len.get() == 0
    }
}

/// Places the tables of one allocation: each gets the next offset aligned for its element
/// type, so a code object's tables share one exact-size block ([`Code`] layout).
struct Planner {
    /// Bytes reserved so far.
    bytes: usize,
}

impl Planner {
    /// An empty block.
    const fn new() -> Self {
        Self { bytes: 0 }
    }

    /// Reserves room for `len` elements of `T`; returns their byte offset.
    const fn reserve<T>(&mut self, len: usize) -> usize {
        const { assert!(align_of::<T>() <= align_of::<Value>()) };
        self.bytes = self.bytes.next_multiple_of(align_of::<T>());
        let offset = self.bytes;
        self.bytes += len * size_of::<T>();
        offset
    }

    /// The block's size in `Value` words (the allocation unit, 8-byte aligned).
    const fn words(&self) -> usize {
        self.bytes.div_ceil(size_of::<Value>())
    }
}

/// A code object; see the module docs.
#[repr(C)]
pub struct Code {
    header: GcHeader,
    argcount: Cell<u32>,
    posonly: Cell<u32>,
    kwonly: Cell<u32>,
    nlocals: Cell<u32>,
    framesize: Cell<u32>,
    param_base: Cell<u32>,
    locals_slot: Cell<u32>,
    param_count: Cell<u32>,
    first_line: Cell<u32>,
    flags: Cell<u32>,
    docstring: Cell<u32>,
    name: ValueCell,
    qualname: ValueCell,
    filename: ValueCell,
    names: ValueCell,
    /// For a stand-in ([`new_stand_in`]): the tuple of the 18 `types.CodeType` fields it was
    /// built from, which its attributes report; `UNBOUND` for compiled code.
    stand_in: ValueCell,
    /// The block of immutable tables, the K block and the execution copy ([`build_block`]).
    block: Cell<*mut Value>,
    /// Its size in `Value` words.
    block_words: Cell<u32>,
    /// The block of the five cache arrays, null until the code first runs ([`materialise`]).
    sites: Cell<*mut Value>,
    /// Its size in `Value` words.
    sites_words: Cell<u32>,
    /// `SiteState::counter` of a cold site of this code (0, or `DISABLED` under
    /// `--no-quicken`).
    cold_counter: Cell<u16>,
    /// Number of subscript sites.
    item_count: Cell<u32>,
    canon: Table<Ins>,
    words: Table<Ins>,
    kblock: Cell<*mut Value>,
    nconsts: Cell<u32>,
    /// The name of each attribute site (immutable descriptors the cache arrays are built from).
    attr_names: Table<NameIdx>,
    /// The name of each global site.
    global_names: Table<NameIdx>,
    /// The `KwNames` constant of each call site, or [`NO_KWNAMES`].
    call_kwnames: Table<u32>,
    /// What each iterator site iterates for.
    iter_kinds: Table<IterSite>,
    attr: Table<AttrCache>,
    global: Table<GlobalCache>,
    call: Table<CallCache>,
    item: Table<ItemCache>,
    iter: Table<IterCache>,
    slot_names: Table<NameIdx>,
    cells: Table<CellDesc>,
    exceptions: Table<ExceptionEntry>,
    live_tops_narrow: Table<u8>,
    live_tops_wide: Table<u16>,
    positions: Table<PositionEntry>,
    loops: Table<u32>,
    hot: Table<u16>,
    /// The JIT's fast-entry slot of the function-entry anchor (null: none).
    jit_entry: Cell<*const EntrySlot>,
    /// The JIT's fast-entry slots of loop and stitch anchors, indexed by
    /// [`Self::jit_slot_index`] (null: no table).
    jit_loops: Cell<*const Cell<*const EntrySlot>>,
    /// The index mask of `jit_loops` (its length minus one).
    jit_loops_mask: Cell<usize>,
    /// The per-instruction collector sets ([`Code::collector_temporaries_at`]), computed the
    /// first time the collector needs them; null until then, released with the code.
    collector_sets: Cell<*mut Option<LiveSets>>,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (null tables, zero counts,
// `0.0` values); `trace` reports every value the object and its buffers hold; fixed size.
unsafe impl HeapObject for Code {
    const KIND: ObjKind = ObjKind::Code;
    const OWNS_EXTERNAL: bool = true;

    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&[
            self.name.get(),
            self.qualname.get(),
            self.filename.get(),
            self.names.get(),
            self.stand_in.get(),
        ]);
        tracer.values(self.consts());
        for site in self.attr.as_slice() {
            tracer.value(site.name);
            // A plan guarded by a type version holds its value weakly: every use first checks
            // the live receiver's type version (versions are never reused), and while it
            // matches the type keeps the value (its method, descriptor or class attribute)
            // alive. A dead type's plan never matches again.
            if site.type_version == 0 {
                tracer.value(site.cached);
            }
            // SAFETY: a non-null `poly` is this site's live entry buffer.
            if let Some(poly) = unsafe { site.poly.as_ref() } {
                for entry in &poly.entries[..poly.len as usize] {
                    if entry.type_version == 0 {
                        tracer.value(entry.cached);
                    }
                }
            }
        }
        for site in self.global.as_slice() {
            tracer.value(site.name);
        }
        for site in self.call.as_slice() {
            tracer.value(site.kwnames);
            // A weak plan (classes, Python functions) proves its objects live through guards
            // on the live callee before any use (`CallCache::weak`); a dead callee's entry never
            // matches again. Native-function plans keep their callee alive.
            if !site.weak {
                tracer.values(&[site.cached, site.init]);
            }
        }
    }

    unsafe fn release(&self) -> usize {
        let poly: usize = self
            .attr
            .as_slice()
            .iter()
            .filter_map(|site| NonNull::new(site.poly))
            // SAFETY: allocated by the attribute slice with one `PolyAttr`, released once here.
            .map(|poly| unsafe { release_buffer(poly, 1) })
            .sum();
        let live = self.collector_sets.replace(null_mut());
        if !live.is_null() {
            // SAFETY: made by `Box::into_raw` in `collector_sets` and released once, here.
            drop(unsafe { Box::from_raw(live) });
        }
        // SAFETY: each block is released once, here; every table is a view into one of them.
        unsafe {
            poly + release_block(&self.sites, &self.sites_words)
                + release_block(&self.block, &self.block_words)
        }
    }
}

/// [`LiveCode`] over a loaded code object's canonical words and tables.
struct CodeLive<'a>(&'a Code);

impl LiveCode for CodeLive<'_> {
    fn words(&self) -> &[Ins] {
        self.0.canon()
    }

    fn nlocals(&self) -> u32 {
        self.0.nlocals() as u32
    }

    fn framesize(&self) -> u32 {
        self.0.framesize() as u32
    }

    fn exceptions(&self) -> &[ExceptionEntry] {
        self.0.exceptions()
    }

    fn loops(&self) -> &[u32] {
        self.0.loops()
    }

    fn function_spec(&self, index: u32) -> Option<FunctionSpec> {
        let value = *self.0.consts().get(index as usize)?;
        value.is_int().then(|| function_spec(value))
    }
}

/// Frees a block a code object owns; returns the bytes freed.
///
/// # Safety
/// `block` is null or was allocated by [`build_block`]/[`materialise`] with exactly `words`
/// values, and is released once.
unsafe fn release_block(block: &Cell<*mut Value>, words: &Cell<u32>) -> usize {
    match NonNull::new(block.get()) {
        // SAFETY: caller contract.
        Some(block) => unsafe { release_buffer(block, words.get() as usize) },
        None => 0,
    }
}

impl Code {
    /// The `types.CodeType` fields of a stand-in ([`new_stand_in`]), in constructor order
    /// (`co_argcount` … `co_cellvars`, 18 items), or `None` for compiled code.
    pub fn stand_in(&self) -> Option<Gc<Tuple>> {
        Gc::<Tuple>::exact(self.stand_in.get())
    }

    /// `co_argcount`: positional parameters, positional-only included.
    #[inline]
    pub const fn argcount(&self) -> usize {
        self.argcount.get() as usize
    }

    /// `co_posonlyargcount`.
    #[inline]
    pub const fn posonly(&self) -> usize {
        self.posonly.get() as usize
    }

    /// `co_kwonlyargcount`.
    #[inline]
    pub const fn kwonly(&self) -> usize {
        self.kwonly.get() as usize
    }

    /// Fixed frame slots; temporaries start here.
    #[inline(always)]
    pub const fn nlocals(&self) -> usize {
        self.nlocals.get() as usize
    }

    /// Slots a frame of this code uses: its top is `BASE + framesize`.
    #[inline(always)]
    pub const fn framesize(&self) -> usize {
        self.framesize.get() as usize
    }

    /// First parameter slot (`CodeUnit::param_base`): one reserved slot for the generator
    /// object of resumable code plus one for the locals mapping of code without `OPTIMIZED`
    /// (codegen.md §1.1); 0 for plain functions, 2 for a top-level-await module.
    #[inline]
    pub const fn param_base(&self) -> usize {
        self.param_base.get() as usize
    }

    /// The slot holding the locals mapping of code without `OPTIMIZED` (module and class
    /// bodies, `exec`/`eval` code): `param_base - 1`, so 0, or 1 in a top-level-await module
    /// whose slot 0 is its coroutine. `None` for optimized code. Every reader of the mapping
    /// (`LOAD_NAME` & co., `locals()`, the binder, `run_with_locals`) uses this.
    #[inline(always)]
    pub const fn locals_slot(&self) -> Option<usize> {
        match self.locals_slot.get() {
            NO_LOCALS_SLOT => None,
            slot => Some(slot as usize),
        }
    }

    /// Parameter slots, `*args` and `**kwargs` included.
    #[inline]
    pub const fn param_count(&self) -> usize {
        self.param_count.get() as usize
    }

    /// The first slot `ENTER` sets to `UNBOUND`: the slot after the parameters.
    #[inline(always)]
    pub const fn clear_start(&self) -> usize {
        self.param_base() + self.param_count()
    }

    /// `co_firstlineno`.
    #[inline]
    pub const fn first_line(&self) -> u32 {
        self.first_line.get()
    }

    /// `co_flags`.
    #[inline]
    pub const fn flags(&self) -> u32 {
        self.flags.get()
    }

    /// True when every flag of `flags` is set.
    #[inline]
    pub const fn has_flags(&self, flags: CodeFlags) -> bool {
        self.flags.get() & flags.bits() == flags.bits()
    }

    /// True for generator, coroutine and async-generator code: calls create the object
    /// instead of running the body.
    #[inline]
    pub const fn is_resumable(&self) -> bool {
        let resumable = CodeFlags::GENERATOR.bits()
            | CodeFlags::COROUTINE.bits()
            | CodeFlags::ASYNC_GENERATOR.bits();
        self.flags.get() & resumable != 0
    }

    /// Sets `CO_ITERABLE_COROUTINE` (`types.coroutine`).
    pub fn set_iterable_coroutine(&self) {
        self.flags.set(self.flags.get() | CO_ITERABLE_COROUTINE);
    }

    /// `co_name`.
    #[inline]
    pub const fn name(&self) -> Value {
        self.name.get()
    }

    /// `co_qualname`.
    #[inline]
    pub const fn qualname(&self) -> Value {
        self.qualname.get()
    }

    /// `co_filename`.
    #[inline]
    pub const fn filename(&self) -> Value {
        self.filename.get()
    }

    /// Every interned identifier the code uses, as an exact tuple indexed by `NameIdx`.
    #[inline]
    pub const fn names(&self) -> Value {
        self.names.get()
    }

    /// The interned name `index`.
    pub fn name_at(&self, index: NameIdx) -> Value {
        let names = Gc::<Tuple>::exact(self.names.get()).expect("code names are a tuple");
        tuple::item(names, index.index())
    }

    /// The canonical instruction words (never quickened).
    #[inline]
    pub const fn canon(&self) -> &[Ins] {
        self.canon.as_slice()
    }

    /// First word of the execution copy: where calls enter (`ENTER`).
    #[inline(always)]
    pub const fn words(&self) -> *mut Ins {
        self.words.as_ptr()
    }

    /// The word offset of `pc`, a pointer into the execution copy.
    ///
    /// # Safety
    /// `pc` must point into or one past this code's execution copy.
    #[inline]
    pub const unsafe fn pc_of(&self, pc: *const Ins) -> u32 {
        // SAFETY: the caller guarantees that `pc` belongs to this execution copy.
        let offset = unsafe { pc.offset_from(self.words.as_ptr()) };
        debug_assert!(
            offset >= 0 && offset as usize <= self.words.len(),
            "PC outside its code"
        );
        offset as u32
    }

    /// The execution-copy pointer for word offset `pc`.
    #[inline]
    pub const fn at(&self, pc: u32) -> *const Ins {
        self.words.as_ptr().wrapping_add(pc as usize)
    }

    /// The word offset of the execution-copy pointer `pc`, if it is an instruction word of
    /// this code (the inverse of [`Self::at`]).
    pub fn offset_of(&self, pc: *const Ins) -> Option<u32> {
        let first = self.at(0).addr();
        let bytes = pc.addr().checked_sub(first)?;
        let offset = bytes / size_of::<Ins>();
        (bytes.is_multiple_of(size_of::<Ins>()) && offset < self.canon().len())
            .then(|| u32::try_from(offset).ok())
            .flatten()
    }

    /// `KBASE` for frames of this code: `K[0]`.
    #[inline(always)]
    pub const fn kbase(&self) -> *const Value {
        self.kblock.get().wrapping_add(KBLOCK_HEADER_WORDS)
    }

    /// The constants `K`, materialised.
    #[inline]
    pub const fn consts(&self) -> &[Value] {
        let kblock = self.kblock.get();
        if kblock.is_null() {
            return &[];
        }
        // SAFETY: a published K block holds the header and `nconsts` initialised values.
        unsafe {
            slice::from_raw_parts(kblock.add(KBLOCK_HEADER_WORDS), self.nconsts.get() as usize)
        }
    }

    /// The docstring's constant index, or [`NO_DOCSTRING`].
    #[inline]
    pub const fn docstring_index(&self) -> u32 {
        self.docstring.get()
    }

    /// The value `MAKE_FUNCTION` copies into `__doc__`: the docstring constant or `None`.
    pub const fn docstring(&self) -> Value {
        match self.docstring.get() {
            NO_DOCSTRING => Value::NONE,
            index => self.consts()[index as usize],
        }
    }

    /// Attribute sites.
    #[inline]
    pub const fn attr_sites(&self) -> &[AttrCache] {
        self.attr.as_slice()
    }

    /// Global sites.
    #[inline]
    pub const fn global_sites(&self) -> &[GlobalCache] {
        self.global.as_slice()
    }

    /// Call sites.
    #[inline]
    pub const fn call_sites(&self) -> &[CallCache] {
        self.call.as_slice()
    }

    /// Item sites.
    #[inline]
    pub const fn item_sites(&self) -> &[ItemCache] {
        self.item.as_slice()
    }

    /// Iterator sites.
    #[inline]
    pub const fn iter_sites(&self) -> &[IterCache] {
        self.iter.as_slice()
    }

    /// True once the code has run: its five cache arrays exist ([`materialise`]). Before,
    /// the site accessors above are empty; the descriptor accessors below always work.
    #[inline]
    pub const fn is_materialised(&self) -> bool {
        !self.sites.get().is_null()
    }

    /// Number of attribute sites.
    #[inline]
    pub const fn attr_site_count(&self) -> usize {
        self.attr_names.len()
    }

    /// Number of global sites.
    #[inline]
    pub const fn global_site_count(&self) -> usize {
        self.global_names.len()
    }

    /// Number of call sites.
    #[inline]
    pub const fn call_site_count(&self) -> usize {
        self.call_kwnames.len()
    }

    /// Number of subscript sites.
    #[inline]
    pub const fn item_site_count(&self) -> usize {
        self.item_count.get() as usize
    }

    /// Number of iterator sites.
    #[inline]
    pub const fn iter_site_count(&self) -> usize {
        self.iter_kinds.len()
    }

    /// The interned name of attribute site `site`.
    pub fn attr_name(&self, site: usize) -> Value {
        self.name_at(self.attr_names.as_slice()[site])
    }

    /// The interned name of global site `site`.
    pub fn global_name(&self, site: usize) -> Value {
        self.name_at(self.global_names.as_slice()[site])
    }

    /// The `KwNames` tuple of call site `site` (`CALL_KW`), `None` for other calls.
    pub const fn call_kwnames(&self, site: usize) -> Value {
        match self.call_kwnames.as_slice()[site] {
            NO_KWNAMES => Value::NONE,
            index => self.consts()[index as usize],
        }
    }

    /// What iterator site `site` iterates for.
    pub const fn iter_site_kind(&self, site: usize) -> IterSite {
        self.iter_kinds.as_slice()[site]
    }

    /// The quickening state of site `index` of `kind`: the record's while the code has run,
    /// the cold state before ([`materialise`] creates every record cold); `None` past the
    /// last site.
    pub const fn site_state(&self, kind: abi::SiteKind, index: usize) -> Option<SiteState> {
        let count = match kind {
            abi::SiteKind::Attr => self.attr_site_count(),
            abi::SiteKind::Global => self.global_site_count(),
            abi::SiteKind::Call => self.call_site_count(),
            abi::SiteKind::Item => self.item_site_count(),
            abi::SiteKind::Iter => self.iter_site_count(),
        };
        if index >= count {
            return None;
        }
        if !self.is_materialised() {
            return Some(SiteState {
                counter: self.cold_counter.get(),
                misses: 0,
                respecs: 0,
            });
        }
        Some(match kind {
            abi::SiteKind::Attr => self.attr_sites()[index].state,
            abi::SiteKind::Global => self.global_sites()[index].state,
            abi::SiteKind::Call => self.call_sites()[index].state,
            abi::SiteKind::Item => self.item_sites()[index].state,
            abi::SiteKind::Iter => self.iter_sites()[index].state,
        })
    }

    /// The opcode in place in the execution copy at word `pc` (a quickened form, or the
    /// canonical opcode): `ENTER` for the entry of code that has not run yet, whose byte is
    /// [`LAZY_ENTRY`] until then; `None` for an X word or a `WIDE` prefix's operand word.
    pub fn execution_op(&self, pc: u32) -> Option<Op> {
        let word = *self.words.as_slice().get(pc as usize)?;
        if pc == 0 && word.op_byte() == LAZY_ENTRY {
            return Some(Op::ENTER);
        }
        word.op()
    }

    /// The name of every fixed slot `0 .. nlocals` (`.generator`, `.locals` for slot 0).
    #[inline]
    pub const fn slot_names(&self) -> &[NameIdx] {
        self.slot_names.as_slice()
    }

    /// The interned name of fixed slot `slot` (for `UnboundLocalError` messages).
    pub fn slot_name(&self, slot: usize) -> Value {
        self.name_at(self.slot_names()[slot])
    }

    /// Cell and free-variable descriptors: `Slot` cells first, then `Closure` cells.
    #[inline]
    pub const fn cells(&self) -> &[CellDesc] {
        self.cells.as_slice()
    }

    /// The exception table, sorted and disjoint.
    #[inline]
    pub const fn exceptions(&self) -> &[ExceptionEntry] {
        self.exceptions.as_slice()
    }

    /// The entry covering word offset `pc`, if any.
    pub fn handler_at(&self, pc: u32) -> Option<ExceptionEntry> {
        let table = self.exceptions();
        let after = table.partition_point(|entry| entry.start <= pc);
        let entry = *table.get(after.checked_sub(1)?)?;
        (pc < entry.end).then_some(entry)
    }

    /// The number of leading frame slots that may hold a live value while the instruction
    /// containing word `pc` executes (codegen.md, "Live tops": one entry per code word, the
    /// WIDE prefix and X words carrying their instruction's value), clamped to
    /// `[nlocals, framesize]`; `framesize` when the code has no table (hand-built units) or
    /// `pc` is past it. Stored as one byte per word when `framesize` fits a byte, else two.
    /// The collector scans exactly these slots of a frame at `pc` and clears the rest.
    pub fn live_top(&self, pc: u32) -> usize {
        let framesize = self.framesize();
        let index = pc as usize;
        let top = if u8::try_from(framesize).is_ok() {
            self.live_tops_narrow
                .as_slice()
                .get(index)
                .map(|&top| usize::from(top))
        } else {
            self.live_tops_wide
                .as_slice()
                .get(index)
                .map(|&top| usize::from(top))
        };
        top.map_or(framesize, |top| {
            top.clamp(self.nlocals().min(framesize), framesize)
        })
    }

    /// [`Self::live_top`] for a code pointer, or `None` when `pc` is not inside this code's
    /// execution copy (a frame whose published PC belongs to another code).
    pub fn live_top_at(&self, pc: *const Ins) -> Option<usize> {
        let start = self.words.as_ptr().addr();
        let offset = pc.addr().checked_sub(start)? / size_of::<Ins>();
        (offset < self.words.len()).then(|| self.live_top(offset as u32))
    }

    /// The collector set's temporaries of the instruction starting at code pointer `pc` (bit
    /// `b` of word `w`: register `nlocals + 64 * w + b`; codegen.md §1.3.1, "Collector sets"),
    /// or `None` when `pc` is not an instruction start of this code's execution copy or the
    /// code has no sets. The collector reports exactly these temporaries of a frame executing
    /// the instruction at `pc` and clears the others below the frame's live top.
    pub fn collector_temporaries_at(&self, pc: *const Ins) -> Option<&[u64]> {
        let start = self.words.as_ptr().addr();
        let offset = pc.addr().checked_sub(start)? / size_of::<Ins>();
        if offset >= self.words.len() {
            return None;
        }
        let sets = self.collector_sets()?;
        let row = sets.index_of(u32::try_from(offset).ok()?)?;
        Some(sets.temporaries(row))
    }

    /// The collector set's temporaries of the instruction CONTAINING code pointer `pc` (an X
    /// word included): for a frame suspended in a call at `ret - 1`, whose collector set
    /// already leaves out that call's result register (codegen.md §1.3.1). `None` as for
    /// [`Self::collector_temporaries_at`].
    pub fn collector_temporaries_within(&self, pc: *const Ins) -> Option<&[u64]> {
        let start = self.words.as_ptr().addr();
        let offset = pc.addr().checked_sub(start)? / size_of::<Ins>();
        if offset >= self.words.len() {
            return None;
        }
        let sets = self.collector_sets()?;
        let row = sets.row_containing(u32::try_from(offset).ok()?)?;
        Some(sets.temporaries(row))
    }

    /// The collector sets, computed on first use (the live tops' analysis,
    /// `compiler::collector_sets`).
    fn collector_sets(&self) -> Option<&LiveSets> {
        let mut table = self.collector_sets.get();
        if table.is_null() {
            let sets = compiler::collector_sets(&CodeLive(self));
            table = Box::into_raw(Box::new(sets));
            self.collector_sets.set(table);
        }
        // SAFETY: set once above from a box that lives until `release`.
        unsafe { (*table).as_ref() }
    }

    /// The position table runs.
    #[inline]
    pub const fn positions(&self) -> &[PositionEntry] {
        self.positions.as_slice()
    }

    /// The source range of the instruction at word offset `pc` ([`Location::NONE`] if none).
    pub fn location(&self, pc: u32) -> Location {
        let table = self.positions();
        let after = table.partition_point(|entry| entry.pc <= pc);
        after
            .checked_sub(1)
            .map_or(Location::NONE, |index| table[index].location)
    }

    /// Loop-header PCs, ascending.
    #[inline]
    pub const fn loops(&self) -> &[u32] {
        self.loops.as_slice()
    }

    /// The hot counters' loop slots ([`Self::loop_counter`]).
    #[inline]
    pub const fn hot(&self) -> *mut u16 {
        self.hot.as_ptr()
    }

    /// The fast-entry slot of the anchor at `pc` (an instruction of the execution copy), as
    /// the JIT engine set it (docs/contracts/jit.md §10.7); null when there is none. A loop
    /// slot is found by the hot-counter hash of `pc`: the caller checks [`EntrySlot::pc`].
    #[inline(always)]
    pub fn jit_slot(&self, pc: *const Ins) -> *const EntrySlot {
        if pc == self.at(0) {
            return self.jit_entry.get();
        }
        let table = self.jit_loops.get();
        if table.is_null() {
            return null();
        }
        // SAFETY: a non-null table has `jit_loops_mask + 1` cells (`set_jit_loops`), and the
        // index is masked by it.
        unsafe { (*table.add(self.jit_slot_index(pc))).get() }
    }

    /// Sets the fast-entry slot of the function-entry anchor (null clears it).
    pub fn set_jit_entry(&self, slot: *const EntrySlot) {
        self.jit_entry.set(slot);
    }

    /// The fast-entry slot table of the loop anchors (null: none).
    pub const fn jit_loops(&self) -> *const Cell<*const EntrySlot> {
        self.jit_loops.get()
    }

    /// Sets the fast-entry slot table of the loop and stitch anchors: null, or `len` cells (a
    /// power of two) that outlive every use (the engine clears it before freeing the table).
    pub fn set_jit_loops(&self, table: *const Cell<*const EntrySlot>, len: usize) {
        debug_assert!(
            table.is_null() || len.is_power_of_two(),
            "slot table length"
        );
        self.jit_loops.set(table);
        self.jit_loops_mask.set(len.saturating_sub(1));
    }

    /// The length of a fast-entry slot table ([`Self::set_jit_loops`]) in which every
    /// instruction of the code has a cell of its own: a power of two at least the word count.
    pub const fn jit_slots_len(&self) -> usize {
        self.canon().len().next_power_of_two()
    }

    /// The cell of the fast-entry slot table that the execution-copy address `pc` selects.
    ///
    /// Distinct for every instruction of the code when the table has
    /// [`Self::jit_slots_len`] cells (the words are consecutive).
    #[inline(always)]
    pub fn jit_slot_index(&self, pc: *const Ins) -> usize {
        (pc.addr() >> 2) & self.jit_loops_mask.get()
    }

    /// The number of loop hot-counter slots.
    pub const fn hot_slots(&self) -> usize {
        self.hot.len()
    }

    /// The loop hot-counter slot the execution-copy address `pc` selects.
    #[inline(always)]
    pub fn hot_slot(&self, pc: *const Ins) -> usize {
        (pc.addr() >> 2) & (self.hot.len() - 1)
    }

    /// The hot counter of the loop header at word offset `header` ([`crate::hot`]): the loop
    /// slot its execution-copy address selects.
    #[inline]
    pub fn loop_counter(&self, header: u32) -> *mut u16 {
        let mask = self.hot.len() - 1;
        let slot = (self.at(header).addr() >> 2) & mask;
        self.hot.as_ptr().wrapping_add(slot)
    }

    /// The function-entry hot counter, in the K block header ([`crate::hot`]).
    #[inline]
    pub const fn entry_counter(&self) -> *mut u16 {
        // SAFETY: a published K block starts with its header; the place is only addressed.
        unsafe { &raw mut (*self.kblock_header()).hot_entry }
    }

    /// Stores constant `index` behind the barrier.
    fn set_const(code: Gc<Self>, rt: &Rt, index: usize, value: Value) {
        debug_assert!(index < code.nconsts.get() as usize);
        rt.barrier(code);
        // SAFETY: the K block holds `nconsts` slots after the header.
        unsafe {
            code.kblock
                .get()
                .add(KBLOCK_HEADER_WORDS + index)
                .write(value);
        };
    }

    /// The K block header.
    const fn kblock_header(&self) -> *mut KBlockHeader {
        self.kblock.get().cast()
    }

    /// The baseline tier's record of this code's machine code (`kbase[-9]`), null when none.
    pub fn baseline(&self) -> *const u8 {
        // SAFETY: the K block header lives as long as the code object.
        unsafe { (*self.kblock_header()).baseline }
    }

    /// Sets the baseline tier's record (`kbase[-9]`); null removes it.
    pub fn set_baseline(&self, record: *const u8) {
        // SAFETY: the K block header lives as long as the code object; it is written only by
        // the thread that runs the code, between instructions.
        unsafe { (*self.kblock_header()).baseline = record };
    }
}

/// `_imp._fix_co_filename(code, filename)`: CPython's `update_compiled_module` rule.
///
/// Nothing changes when `code`'s filename already equals `filename`. Otherwise `code` and,
/// recursively, every code constant whose filename equals `code`'s original filename get
/// `filename`; code constants with any other filename (and their children) are left alone.
/// `filename` must be a str (`TypeError` like the argument clinic's otherwise).
pub fn fix_filename(rt: &mut Rt, code: Gc<Code>, filename: Value) -> PyResult<()> {
    let Some(new) = Gc::<Str>::downcast(filename) else {
        let message = format!(
            "_fix_co_filename() argument 2 must be str, not {}",
            rt.arg_type_name(filename)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    let Some(original) = Gc::<Str>::downcast(code.filename()) else {
        return Ok(());
    };
    if !string::eq(original, new) {
        rename_code(rt, code, original, filename);
    }
    Ok(())
}

/// Gives `code` and its code constants named `original` the filename `filename`.
fn rename_code(rt: &Rt, code: Gc<Code>, original: Gc<Str>, filename: Value) {
    if !Gc::<Str>::downcast(code.filename()).is_some_and(|current| string::eq(current, original)) {
        return;
    }
    code.filename.set(rt, code, filename);
    for &constant in code.consts() {
        if let Some(child) = Gc::<Code>::downcast(constant) {
            rename_code(rt, child, original, filename);
        }
    }
}

/// The K block header of the running code.
///
/// # Safety
/// `kbase` is the `KBASE` of a running frame.
#[inline(always)]
pub const unsafe fn kblock_header<'a>(kbase: *const Value) -> &'a KBlockHeader {
    // SAFETY: `KBASE` points just past the header inside the code's K block (caller
    // contract), and the code outlives its frames.
    unsafe { &*kbase.cast::<KBlockHeader>().sub(1) }
}

/// The function-entry hot counter of the code whose K block `kbase` points into
/// (`kbase[-8]`, bits 32..48).
///
/// # Safety
/// As [`kblock_header`].
#[inline(always)]
pub const unsafe fn entry_counter_at(kbase: *const Value) -> *mut u16 {
    // SAFETY: the header sits just below `KBASE` in the code's writable K block (caller
    // contract); the place is only addressed here.
    unsafe { &raw mut (*kbase.cast::<KBlockHeader>().sub(1).cast_mut()).hot_entry }
}

/// The running frame's code object, from `kbase[-6]`.
///
/// # Safety
/// As [`kblock_header`].
#[inline(always)]
pub const unsafe fn running_code(st: &St) -> Gc<Code> {
    // SAFETY: caller contract.
    unsafe { running_code_at(st.kbase) }
}

/// The code object whose K block `kbase` points into, from `kbase[-6]`.
///
/// # Safety
/// As [`kblock_header`].
#[inline(always)]
pub const unsafe fn running_code_at(kbase: *const Value) -> Gc<Code> {
    // SAFETY: `kbase[-6]` is the code object's own value (caller contract).
    unsafe {
        Gc::from_header(NonNull::new_unchecked(
            kblock_header(kbase).code.as_ptr::<GcHeader>(),
        ))
    }
}

/// Attribute site `site` of the running code.
///
/// # Safety
/// As [`kblock_header`]; `site` is a verified `I_ATTR` operand.
#[inline(always)]
pub const unsafe fn attr_site(st: &St, site: usize) -> *mut AttrCache {
    // SAFETY: caller contract; the verifier bounds the site index.
    unsafe { kblock_header(st.kbase).attr.add(site) }
}

/// Global site `site` of the running code.
///
/// # Safety
/// As [`attr_site`], for an `I_GLOBAL` operand.
#[inline(always)]
pub const unsafe fn global_site(st: &St, site: usize) -> *mut GlobalCache {
    // SAFETY: caller contract.
    unsafe { kblock_header(st.kbase).global.add(site) }
}

/// Call site `site` of the running code.
///
/// # Safety
/// As [`attr_site`], for an `I_CALL` X word.
#[inline(always)]
pub const unsafe fn call_site(st: &St, site: usize) -> *mut CallCache {
    // SAFETY: caller contract.
    unsafe { kblock_header(st.kbase).call.add(site) }
}

/// Item site `site` of the running code.
///
/// # Safety
/// As [`attr_site`], for an `I_ITEM` X word.
#[inline(always)]
pub const unsafe fn item_site(st: &St, site: usize) -> *mut ItemCache {
    // SAFETY: caller contract.
    unsafe { kblock_header(st.kbase).item.add(site) }
}

/// Iterator site `site` of the running code.
///
/// # Safety
/// As [`attr_site`], for an `I_ITER` operand.
#[inline(always)]
pub const unsafe fn iter_site(st: &St, site: usize) -> *mut IterCache {
    // SAFETY: caller contract.
    unsafe { kblock_header(st.kbase).iter.add(site) }
}

/// Registers the `Code` family and the `code` type's layout.
pub fn init(rt: &mut Rt) {
    rt.register_kind::<Code>();
    rt.set_builtin_layout(
        BuiltinType::Code,
        InstanceLayout {
            basic_size: size_of::<Code>() as u32,
            ..InstanceLayout::family(ObjKind::Code)
        },
    );
}

/// Builds the `Code` object for `unit` and, recursively, its nested units.
///
/// One block holds the K block, the canonical words, the execution copy and every other
/// table ([`build_block`]); the cache arrays wait for the first execution ([`materialise`]).
pub fn load(vm: &mut VmThread, unit: &CodeUnit) -> PyResult<Gc<Code>> {
    let ty = vm.rt.ty(BuiltinType::Code);
    let code = vm.rt.alloc::<Code>(ty, size_of::<Code>())?;
    set_scalars(code, unit);
    let counters = Counters::of(vm);
    code.cold_counter
        .set(SiteState::cold(vm.config().quicken).counter);
    let narrow = u8::try_from(unit.framesize).is_ok();
    let parts = BlockParts {
        nconsts: unit.consts.len(),
        canon: &unit.code,
        slot_names: &unit.slot_names,
        cells: &unit.cells,
        exceptions: &unit.exceptions,
        tops: if narrow {
            Tops::Narrowing(&unit.live_tops)
        } else {
            Tops::Wide(&unit.live_tops)
        },
        positions: &unit.positions,
        loops: &unit.loops,
        attr_names: &unit.sites.attr,
        global_names: &unit.sites.global,
        call_kwnames: CallNames::Unit(&unit.sites.call),
        iter_kinds: &unit.sites.iter,
        item_count: unit.sites.item,
    };
    let rt = &mut vm.rt;
    build_block(rt, code, &parts, counters)?;
    for (cell, text) in [
        (&code.name, &unit.name),
        (&code.qualname, &unit.qualname),
        (&code.filename, &unit.filename),
    ] {
        let value = string::from_str(rt, text)?;
        cell.set(rt, code, value);
    }
    let names = rooted(rt, unit.names.len(), |rt, slots| {
        for (slot, name) in slots.iter_mut().zip(&unit.names) {
            *slot = intern_name(rt, name)?;
        }
        tuple::from_slice(rt, slots)
    })?;
    code.names.set(rt, code, names);
    for (index, constant) in unit.consts.iter().enumerate() {
        let value = constant_value(vm, code, unit, constant)?;
        Code::set_const(code, &vm.rt, index, value);
    }
    Ok(code)
}

/// Copies the frame shape and flags (no allocation).
fn set_scalars(code: Gc<Code>, unit: &CodeUnit) {
    let param_base = unit.param_base();
    code.argcount.set(unit.argcount);
    code.posonly.set(unit.posonly);
    code.kwonly.set(unit.kwonly);
    code.nlocals.set(unit.nlocals);
    code.framesize.set(unit.framesize);
    code.param_base.set(param_base);
    code.locals_slot
        .set(if unit.flags.contains(CodeFlags::OPTIMIZED) {
            NO_LOCALS_SLOT
        } else {
            param_base - 1
        });
    code.param_count.set(unit.param_count());
    code.first_line.set(unit.first_line);
    code.flags.set(unit.flags.bits());
    code.docstring
        .set(unit.docstring.map_or(NO_DOCSTRING, ConstIdx::raw));
}

/// [`Code::call_kwnames`] of a call site without keyword names.
pub const NO_KWNAMES: u32 = u32::MAX;

/// The opcode byte of a code object's entry in its execution copy until the code first runs.
///
/// It is the top of the reserved `J*` range (`abi::JIT_OPCODES`) and never an `Op`. Every
/// dispatch table's reserved-byte handler sees it at pc 0, materialises the code
/// ([`materialise`]), restores `ENTER` and runs it: the hook costs nothing once the code has
/// run.
pub const LAZY_ENTRY: u8 = 0xef;

const _: () = assert!(
    Op::from_u8(LAZY_ENTRY).is_none(),
    "the lazy entry byte must not be an opcode"
);

/// The live tops a block receives.
enum Tops<'a> {
    /// One byte per word.
    Narrow(&'a [u8]),
    /// Two bytes per word.
    Wide(&'a [u16]),
    /// Two-byte values stored one byte per word (the frame fits a byte).
    Narrowing(&'a [u16]),
}

/// The keyword-name descriptors of the call sites a block receives.
enum CallNames<'a> {
    /// From a compiled unit.
    Unit(&'a [CallSite]),
    /// Copied from another code object.
    Copy(&'a [u32]),
}

impl CallNames<'_> {
    /// Number of call sites.
    const fn len(&self) -> usize {
        match self {
            Self::Unit(sites) => sites.len(),
            Self::Copy(indices) => indices.len(),
        }
    }

    /// The [`NO_KWNAMES`]-or-constant-index descriptors.
    fn indices(&self) -> impl Iterator<Item = u32> + '_ {
        let unit: &[CallSite] = match self {
            Self::Unit(sites) => sites,
            Self::Copy(_) => &[],
        };
        let copied: &[u32] = match self {
            Self::Unit(_) => &[],
            Self::Copy(indices) => indices,
        };
        unit.iter()
            .map(|site| site.kwnames.map_or(NO_KWNAMES, ConstIdx::raw))
            .chain(copied.iter().copied())
    }
}

/// Everything a code object's block holds besides the constants' values.
struct BlockParts<'a> {
    /// Number of constants (`K` slots, set to `None` until filled).
    nconsts: usize,
    /// Canonical words; the execution copy starts as a copy of them.
    canon: &'a [Ins],
    /// Fixed-slot names.
    slot_names: &'a [NameIdx],
    /// Cell descriptors.
    cells: &'a [CellDesc],
    /// Exception table.
    exceptions: &'a [ExceptionEntry],
    /// Live tops.
    tops: Tops<'a>,
    /// Position table.
    positions: &'a [PositionEntry],
    /// Loop headers.
    loops: &'a [u32],
    /// Attribute-site names.
    attr_names: &'a [NameIdx],
    /// Global-site names.
    global_names: &'a [NameIdx],
    /// Call-site keyword names.
    call_kwnames: CallNames<'a>,
    /// Iterator-site purposes.
    iter_kinds: &'a [IterSite],
    /// Number of subscript sites.
    item_count: u32,
}

/// The values hot counters start at.
#[derive(Clone, Copy)]
struct Counters {
    /// Every loop slot.
    loop_slots: u16,
    /// The function-entry counter.
    entry: u16,
}

impl Counters {
    /// The thresholds of `vm`'s configuration ([`hot::rearm`]).
    const fn of(vm: &VmThread) -> Self {
        Self {
            loop_slots: hot::rearm(vm.config(), true),
            entry: hot::rearm(vm.config(), false),
        }
    }
}

/// Allocates `code`'s block (one exact-size allocation: the K block with every constant
/// `None`, the canonical words, the execution copy with [`LAZY_ENTRY`] at its entry, the
/// position, exception, live-top, cell, slot-name and loop tables, the site descriptors and
/// the hot counters) and publishes its tables. Allocates outside the heap, so it never
/// collects. The cache arrays are left to [`materialise`].
fn build_block(
    rt: &mut Rt,
    code: Gc<Code>,
    parts: &BlockParts<'_>,
    counters: Counters,
) -> PyResult<()> {
    let tops_len = match parts.tops {
        Tops::Narrow(tops) => tops.len(),
        Tops::Wide(tops) | Tops::Narrowing(tops) => tops.len(),
    };
    let slots = hot::loop_slots(parts.loops);
    let lengths = [
        parts.nconsts,
        parts.canon.len(),
        parts.slot_names.len(),
        parts.cells.len(),
        parts.exceptions.len(),
        tops_len,
        parts.positions.len(),
        parts.loops.len(),
        parts.attr_names.len(),
        parts.global_names.len(),
        parts.call_kwnames.len(),
        parts.iter_kinds.len(),
        slots,
    ];
    if lengths.iter().any(|&len| u32::try_from(len).is_err()) {
        return Err(rt.raise(Exc::SystemError, "code object table too large"));
    }
    debug_assert_eq!(
        parts.canon.first().and_then(|ins| ins.op()),
        Some(Op::ENTER),
        "code starts with ENTER"
    );
    let mut plan = Planner::new();
    let kblock = plan.reserve::<Value>(KBLOCK_HEADER_WORDS + parts.nconsts);
    let canon = plan.reserve::<Ins>(parts.canon.len());
    let words = plan.reserve::<Ins>(parts.canon.len());
    let positions = plan.reserve::<PositionEntry>(parts.positions.len());
    let exceptions = plan.reserve::<ExceptionEntry>(parts.exceptions.len());
    let cells = plan.reserve::<CellDesc>(parts.cells.len());
    let slot_names = plan.reserve::<NameIdx>(parts.slot_names.len());
    let loops = plan.reserve::<u32>(parts.loops.len());
    let attr_names = plan.reserve::<NameIdx>(parts.attr_names.len());
    let global_names = plan.reserve::<NameIdx>(parts.global_names.len());
    let call_kwnames = plan.reserve::<u32>(parts.call_kwnames.len());
    let hot = plan.reserve::<u16>(slots);
    let tops = match parts.tops {
        Tops::Narrow(_) | Tops::Narrowing(_) => plan.reserve::<u8>(tops_len),
        Tops::Wide(_) => plan.reserve::<u16>(tops_len),
    };
    let iter_kinds = plan.reserve::<IterSite>(parts.iter_kinds.len());
    let total = plan.words();
    let Ok(total_words) = u32::try_from(total) else {
        return Err(rt.raise(Exc::SystemError, "code object table too large"));
    };
    let block = rt.buffer_alloc::<Value>(total)?.as_ptr();
    let base = block.cast::<u8>();
    // SAFETY: the planner gave every table an aligned, disjoint range inside the fresh
    // block of `total` values, and checked that every length fits `u32`; the K block comes
    // first at offset 0, 8-byte aligned like its header.
    unsafe {
        let kblock = base.add(kblock).cast::<Value>();
        kblock.cast::<KBlockHeader>().write(KBlockHeader {
            baseline: core::ptr::null(),
            hot_mask: slots as u32 - 1,
            hot_entry: counters.entry,
            hot_spare: 0,
            hot: base.add(hot).cast::<u16>(),
            code: code.value(rt),
            attr: null_mut(),
            global: null_mut(),
            call: null_mut(),
            item: null_mut(),
            iter: null_mut(),
        });
        for index in 0..parts.nconsts {
            kblock.add(KBLOCK_HEADER_WORDS + index).write(Value::NONE);
        }
        let len = parts.canon.len();
        code.canon
            .place(base, canon, len, parts.canon.iter().copied());
        code.words
            .place(base, words, len, parts.canon.iter().copied());
        if let Some(entry) = parts.canon.first() {
            let lazy = Ins::from_bits((entry.bits() & !0xff) | u32::from(LAZY_ENTRY));
            code.words.as_ptr().write(lazy);
        }
        let positions_len = parts.positions.len();
        code.positions.place(
            base,
            positions,
            positions_len,
            parts.positions.iter().copied(),
        );
        let exceptions_len = parts.exceptions.len();
        code.exceptions.place(
            base,
            exceptions,
            exceptions_len,
            parts.exceptions.iter().copied(),
        );
        code.cells
            .place(base, cells, parts.cells.len(), parts.cells.iter().copied());
        let slot_names_len = parts.slot_names.len();
        code.slot_names.place(
            base,
            slot_names,
            slot_names_len,
            parts.slot_names.iter().copied(),
        );
        code.loops
            .place(base, loops, parts.loops.len(), parts.loops.iter().copied());
        let attr_len = parts.attr_names.len();
        code.attr_names
            .place(base, attr_names, attr_len, parts.attr_names.iter().copied());
        let global_len = parts.global_names.len();
        code.global_names.place(
            base,
            global_names,
            global_len,
            parts.global_names.iter().copied(),
        );
        let call_len = parts.call_kwnames.len();
        code.call_kwnames
            .place(base, call_kwnames, call_len, parts.call_kwnames.indices());
        code.hot
            .place(base, hot, slots, core::iter::repeat(counters.loop_slots));
        match parts.tops {
            Tops::Narrow(values) => {
                code.live_tops_narrow
                    .place(base, tops, tops_len, values.iter().copied());
            }
            Tops::Narrowing(values) => {
                code.live_tops_narrow.place(
                    base,
                    tops,
                    tops_len,
                    values.iter().map(|&top| top as u8),
                );
            }
            Tops::Wide(values) => {
                code.live_tops_wide
                    .place(base, tops, tops_len, values.iter().copied());
            }
        }
        let iter_len = parts.iter_kinds.len();
        code.iter_kinds
            .place(base, iter_kinds, iter_len, parts.iter_kinds.iter().copied());
        code.kblock.set(kblock);
    }
    code.item_count.set(parts.item_count);
    code.nconsts.set(parts.nconsts as u32);
    code.block.set(block);
    code.block_words.set(total_words);
    Ok(())
}

/// Creates the cache arrays of `code` the first time it runs, all cold, in one exact-size block.
///
/// It points the K block header at them and restores `ENTER` at the entry of the execution
/// copy (from then on the entry costs nothing). Nothing when it already ran. `MemoryError`
/// leaves the code as it was (still callable).
///
/// Every way into code passes through its entry (word 0) before any other instruction:
/// calls, `ENTRY` frames (module, class and `exec`/`eval` bodies), continuation frames and
/// the first resume of a generator or coroutine all start there, a `throw()` into a created
/// generator unwinds from word 0 without running anything, and `code.replace()` copies and
/// cache-loaded code are built by [`build_block`] like any other.
pub fn materialise(vm: &mut VmThread, code: Gc<Code>) -> PyResult<()> {
    if code.is_materialised() {
        return Ok(());
    }
    if vm.take_materialise_failure() {
        return Err(vm.rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let state = SiteState {
        counter: code.cold_counter.get(),
        misses: 0,
        respecs: 0,
    };
    let (attr_len, global_len, call_len) = (
        code.attr_site_count(),
        code.global_site_count(),
        code.call_site_count(),
    );
    let (item_len, iter_len) = (code.item_site_count(), code.iter_site_count());
    let mut plan = Planner::new();
    let attr = plan.reserve::<AttrCache>(attr_len);
    let global = plan.reserve::<GlobalCache>(global_len);
    let call = plan.reserve::<CallCache>(call_len);
    let item = plan.reserve::<ItemCache>(item_len);
    let iter = plan.reserve::<IterCache>(iter_len);
    // Every length fits `u32`: the descriptors' tables did.
    let total = plan.words();
    let rt = &mut vm.rt;
    let block = rt.buffer_alloc::<Value>(total)?.as_ptr();
    let base = block.cast::<u8>();
    // SAFETY: the planner gave every array an aligned, disjoint range inside the fresh block
    // of `total` values. The names and keyword tuples written are also held by the code's
    // names tuple and K block, and nothing here allocates on the heap, so nothing collects.
    unsafe {
        code.attr.place(
            base,
            attr,
            attr_len,
            (0..attr_len).map(|site| AttrCache::new(code.attr_name(site), state)),
        );
        code.global.place(
            base,
            global,
            global_len,
            (0..global_len).map(|site| GlobalCache::new(code.global_name(site), state)),
        );
        code.call.place(
            base,
            call,
            call_len,
            (0..call_len).map(|site| CallCache::new(code.call_kwnames(site), state)),
        );
        code.item.place(
            base,
            item,
            item_len,
            core::iter::repeat(ItemCache { state, aux: 0 }),
        );
        code.iter.place(
            base,
            iter,
            iter_len,
            (0..iter_len).map(|site| IterCache {
                site: code.iter_site_kind(site),
                fusion: 0,
                state,
            }),
        );
    }
    code.sites.set(block);
    code.sites_words.set(total as u32);
    rt.barrier(code);
    let header = code.kblock_header();
    // SAFETY: the K block was published by `build_block`; handlers read these pointers only
    // in code that has run, which it has not until the entry is restored below.
    unsafe {
        (*header).attr = code.attr.as_ptr();
        (*header).global = code.global.as_ptr();
        (*header).call = code.call.as_ptr();
        (*header).item = code.item.as_ptr();
        (*header).iter = code.iter.as_ptr();
        code.words.as_ptr().write(code.canon()[0]);
    }
    Ok(())
}

/// The lazy-entry hook ([`LAZY_ENTRY`]): materialises the code of the frame at the published
/// `th.base` ([`materialise`]). Returns `NONE`, or `ERR` with `MemoryError` pending.
///
/// # Safety
/// `th` is the running thread with `pc` (the code's entry) and `base` published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn materialise_entry(th: *mut Thread) -> u64 {
    // SAFETY: caller contract; nothing else borrows the interpreter state during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the published frame runs code, whose K block names it.
    let code = unsafe { running_code_at(crate::frame::kbase_of(vm.rt.th.base)) };
    unit_to_abi(materialise(vm, code))
}

/// `K[i]` for one pool entry (codegen.md §1.4). Entries refer only to earlier ones, which
/// are already in the K block.
fn constant_value(
    vm: &mut VmThread,
    code: Gc<Code>,
    unit: &CodeUnit,
    constant: &Constant,
) -> PyResult<Value> {
    let rt = &mut vm.rt;
    match constant {
        Constant::None => Ok(Value::NONE),
        Constant::Ellipsis => Ok(Value::ELLIPSIS),
        Constant::Bool(truth) => Ok(Value::from_bool(*truth)),
        Constant::Int(value) => int_value(rt, value),
        Constant::Float(bits) => Ok(Value::from_f64(f64::from_bits(*bits))),
        Constant::Complex { real, imag } => {
            complex::new(rt, f64::from_bits(*real), f64::from_bits(*imag))
        }
        Constant::Str(text) => str_value(rt, text),
        Constant::Bytes(data) => bytes::from_bytes(rt, data),
        Constant::Tuple(items) | Constant::Template(items) => const_tuple(rt, code, items),
        Constant::FrozenSet(items) => {
            let items = const_tuple(rt, code, items)?;
            let frozenset = rt.ty(BuiltinType::FrozenSet).value(rt);
            call::call(rt, frozenset, &[items], Value::NONE)
        }
        Constant::Slice { start, stop, step } => {
            let consts = code.consts();
            let (start, stop, step) = (
                consts[start.index()],
                consts[stop.index()],
                consts[step.index()],
            );
            slice_object::new(rt, start, stop, step)
        }
        Constant::Code(child) => {
            let child = load(vm, &unit.children[*child as usize])?;
            Ok(child.value(&vm.rt))
        }
        Constant::Function(spec) => function_spec_value(rt, *spec),
        Constant::KwNames(names) => name_tuple(rt, code, names),
        Constant::ClassPattern(pattern) => {
            let keywords = name_tuple(rt, code, &pattern.keywords)?;
            let Some(positional) = Value::int(i64::from(pattern.positional)) else {
                return Err(rt.raise(Exc::SystemError, "class pattern too large"));
            };
            rooted(rt, 2, |rt, slots| {
                slots.copy_from_slice(&[positional, keywords]);
                tuple::from_slice(rt, slots)
            })
        }
        Constant::Intrinsic(intrinsic) => intrinsic_value(vm, *intrinsic),
    }
}

/// An exact int constant: immediate when it fits (V3), else a big int.
fn int_value(rt: &mut Rt, value: &Int) -> PyResult<Value> {
    match value {
        Int::Small(small) => Value::int(*small).map_or_else(|| int::from_i64(rt, *small), Ok),
        Int::Big {
            negative,
            magnitude,
        } => {
            let mut digits = String::with_capacity(magnitude.len() * 8 + 1);
            if *negative {
                digits.push('-');
            }
            let mut limbs = magnitude.iter().rev();
            if let Some(top) = limbs.next() {
                let _ = write!(digits, "{top:x}");
            }
            for limb in limbs {
                let _ = write!(digits, "{limb:08x}");
            }
            int::from_str_radix(rt, &digits, 16)
        }
    }
}

/// An exact str constant, interned when it looks like an identifier (CPython's
/// `all_name_chars`: ASCII letters, digits and `_` only).
fn str_value(rt: &mut Rt, text: &PyString) -> PyResult<Value> {
    let text = text.as_py_str();
    let value = if let Some(utf8) = text.as_str() {
        string::from_str(rt, utf8)?
    } else {
        let points: Vec<u32> = text.code_points().collect();
        string::from_code_points(rt, &points)?
    };
    let name_like = text
        .as_bytes()
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_');
    match Gc::<Str>::exact(value) {
        Some(string) if name_like => intern::intern(rt, string),
        _ => Ok(value),
    }
}

/// The interned str for an identifier.
fn intern_name(rt: &mut Rt, text: &str) -> PyResult<Value> {
    let value = string::from_str(rt, text)?;
    let Some(string) = Gc::<Str>::exact(value) else {
        return Err(rt.raise(Exc::SystemError, "string::from_str returned a non-str"));
    };
    intern::intern(rt, string)
}

/// An exact tuple of earlier constants.
fn const_tuple(rt: &mut Rt, code: Gc<Code>, items: &[ConstIdx]) -> PyResult<Value> {
    rooted(rt, items.len(), |rt, slots| {
        for (slot, index) in slots.iter_mut().zip(items) {
            *slot = code.consts()[index.index()];
        }
        tuple::from_slice(rt, slots)
    })
}

/// An exact tuple of interned names.
fn name_tuple(rt: &mut Rt, code: Gc<Code>, names: &[NameIdx]) -> PyResult<Value> {
    rooted(rt, names.len(), |rt, slots| {
        for (slot, &name) in slots.iter_mut().zip(names) {
            *slot = code.name_at(name);
        }
        tuple::from_slice(rt, slots)
    })
}

/// The object for an intrinsic; `SystemError` when the builtins crate did not install it.
fn intrinsic_value(vm: &mut VmThread, intrinsic: Intrinsic) -> PyResult<Value> {
    let value = vm.intrinsic(intrinsic);
    if value.is_unbound() {
        return Err(vm.rt.raise(
            Exc::SystemError,
            format_args!("x2: intrinsic {intrinsic:?} is not installed"),
        ));
    }
    Ok(value)
}

/// Bits of [`FunctionInputs`] in an encoded function spec.
const SPEC_INPUT_BITS: u32 = 4;
/// Bits of the window base in an encoded function spec.
const SPEC_BASE_BITS: u32 = 20;
/// The input flags in window order.
const SPEC_INPUTS: [FunctionInputs; 4] = [
    FunctionInputs::DEFAULTS,
    FunctionInputs::KWDEFAULTS,
    FunctionInputs::ANNOTATE,
    FunctionInputs::TYPE_PARAMS,
];

/// A `MAKE_FUNCTION` spec as `K[C]`: a runtime-private immediate int
/// `inputs | base << 4 | cells << 24` (never visible to Python code).
fn function_spec_value(rt: &mut Rt, spec: FunctionSpec) -> PyResult<Value> {
    let encoded = (spec.base < 1 << SPEC_BASE_BITS)
        .then(|| {
            i64::from(spec.inputs.bits())
                | i64::from(spec.base) << SPEC_INPUT_BITS
                | i64::from(spec.cells) << (SPEC_INPUT_BITS + SPEC_BASE_BITS)
        })
        .and_then(Value::int);
    match encoded {
        Some(value) => Ok(value),
        None => Err(rt.raise(Exc::SystemError, "MAKE_FUNCTION spec out of range")),
    }
}

/// Decodes `MAKE_FUNCTION`'s `K[C]`: the window's optional inputs, its first slot and its
/// closure-cell count (codegen.md §1.5.2).
pub fn function_spec(value: Value) -> FunctionSpec {
    let bits = value.as_int() as u64;
    let mut inputs = FunctionInputs::empty();
    for flag in SPEC_INPUTS {
        if bits & u64::from(flag.bits()) != 0 {
            inputs |= flag;
        }
    }
    FunctionSpec {
        inputs,
        base: ((bits >> SPEC_INPUT_BITS) & ((1 << SPEC_BASE_BITS) - 1)) as u32,
        cells: (bits >> (SPEC_INPUT_BITS + SPEC_BASE_BITS)) as u32,
    }
}

/// Decodes `MATCH_CLASS`'s `K[X]`, an exact tuple `(positional count, keyword-name tuple)`.
pub fn class_pattern(value: Value) -> (usize, Value) {
    let spec = Gc::<Tuple>::exact(value).expect("class pattern constants are tuples");
    (tuple::item(spec, 0).as_int() as usize, tuple::item(spec, 1))
}

/// What [`replace`] changes in a copy of a code object; `None` keeps the original's field.
///
/// The callers (`code.replace`, `copy.replace`) validate the values; this module only builds
/// the copy. Values here are also held by the caller's arguments.
#[derive(Debug, Default)]
pub struct CodeReplace {
    /// `co_name` (a `str`).
    pub name: Option<Value>,
    /// `co_qualname` (a `str`).
    pub qualname: Option<Value>,
    /// `co_filename` (a `str`).
    pub filename: Option<Value>,
    /// `co_firstlineno`.
    pub first_line: Option<u32>,
    /// `co_flags`; only bits that do not change the frame layout may differ.
    pub flags: Option<u32>,
    /// New constants: an exact tuple and, for each of its items, the `K` index it replaces.
    pub consts: Option<(Value, Vec<usize>)>,
    /// A new names tuple (an exact tuple of interned `str`) indexed like the original's and
    /// possibly longer; attribute and global sites take their names from it at the same
    /// positions.
    pub names: Option<Value>,
    /// New names of the fixed slots, indices into the (new) names tuple.
    pub slot_names: Option<Vec<NameIdx>>,
    /// New cell descriptors (renamed cells), same sources.
    pub cells: Option<Vec<CellDesc>>,
}

/// Copies `code` with `changes` applied, ready to run.
///
/// `code.replace(**kwargs)`: the copy gets its own block ([`build_block`]) with the original's
/// tables (canonical words, slot names, cells, exception table, live tops, positions, loops,
/// site descriptors), fresh hot counters, an execution copy that has not run (cold sites,
/// created at its first execution like any other code: [`materialise`]), and a K block
/// copied from the original before `changes.consts` patch it. Site names follow the names
/// tuple by position and keyword-name tuples follow `K` by position, so a renamed tuple or
/// replaced constant reaches the sites. Nested code objects are shared, as CPython shares
/// them.
pub fn replace(vm: &mut VmThread, code: Gc<Code>, changes: &CodeReplace) -> PyResult<Gc<Code>> {
    let ty = vm.rt.ty(BuiltinType::Code);
    let copy = vm.rt.alloc::<Code>(ty, size_of::<Code>())?;
    for (target, source) in [
        (&copy.argcount, &code.argcount),
        (&copy.posonly, &code.posonly),
        (&copy.kwonly, &code.kwonly),
        (&copy.nlocals, &code.nlocals),
        (&copy.framesize, &code.framesize),
        (&copy.param_base, &code.param_base),
        (&copy.locals_slot, &code.locals_slot),
        (&copy.param_count, &code.param_count),
        (&copy.docstring, &code.docstring),
    ] {
        target.set(source.get());
    }
    copy.first_line
        .set(changes.first_line.unwrap_or_else(|| code.first_line()));
    copy.flags
        .set(changes.flags.unwrap_or_else(|| code.flags()));
    copy.cold_counter
        .set(SiteState::cold(vm.config().quicken).counter);
    let counters = Counters::of(vm);
    // CPython's line table is relative to `co_firstlineno`: replacing it moves every line.
    let shifted: Option<Vec<PositionEntry>> = changes.first_line.and_then(|first| {
        let delta = i64::from(first) - i64::from(code.first_line());
        (delta != 0).then(|| {
            let shift = |line: u32| {
                if line == 0 {
                    0
                } else {
                    u32::try_from((i64::from(line) + delta).max(1)).unwrap_or(u32::MAX)
                }
            };
            code.positions()
                .iter()
                .map(|entry| PositionEntry {
                    pc: entry.pc,
                    location: Location {
                        line: shift(entry.location.line),
                        end_line: shift(entry.location.end_line),
                        ..entry.location
                    },
                })
                .collect()
        })
    });
    let parts = BlockParts {
        nconsts: code.consts().len(),
        canon: code.canon(),
        slot_names: changes
            .slot_names
            .as_deref()
            .unwrap_or_else(|| code.slot_names()),
        cells: changes.cells.as_deref().unwrap_or_else(|| code.cells()),
        exceptions: code.exceptions(),
        // `build_block` fills exactly one of the two live-top tables.
        tops: if code.live_tops_wide.is_empty() {
            Tops::Narrow(code.live_tops_narrow.as_slice())
        } else {
            Tops::Wide(code.live_tops_wide.as_slice())
        },
        positions: shifted.as_deref().unwrap_or_else(|| code.positions()),
        loops: code.loops(),
        attr_names: code.attr_names.as_slice(),
        global_names: code.global_names.as_slice(),
        call_kwnames: CallNames::Copy(code.call_kwnames.as_slice()),
        iter_kinds: code.iter_kinds.as_slice(),
        item_count: code.item_count.get(),
    };
    let rt = &mut vm.rt;
    build_block(rt, copy, &parts, counters)?;
    for (cell, original, new) in [
        (&copy.name, code.name(), changes.name),
        (&copy.qualname, code.qualname(), changes.qualname),
        (&copy.filename, code.filename(), changes.filename),
        (&copy.names, code.names(), changes.names),
        (&copy.stand_in, code.stand_in.get(), None),
    ] {
        cell.set(rt, copy, new.unwrap_or(original));
    }
    for (index, &value) in code.consts().iter().enumerate() {
        Code::set_const(copy, rt, index, value);
    }
    if let Some((values, indices)) = &changes.consts {
        let values = Gc::<Tuple>::exact(*values).expect("replacement constants are a tuple");
        for (item, &index) in indices.iter().enumerate() {
            Code::set_const(copy, rt, index, tuple::item(values, item));
        }
    }
    Ok(copy)
}

/// The fields of a stand-in code object ([`new_stand_in`]), validated by the caller.
#[derive(Clone, Copy, Debug)]
pub struct StandIn {
    /// `co_argcount`.
    pub argcount: u32,
    /// `co_posonlyargcount`.
    pub posonly: u32,
    /// `co_kwonlyargcount`.
    pub kwonly: u32,
    /// `co_flags` (CPython's values: `0x04` `*args`, `0x08` `**kwargs`, `0x20` generator,
    /// `0x80` coroutine, `0x200` async generator).
    pub flags: u32,
    /// `co_firstlineno`; lines below 1 place the code at line 0.
    pub first_line: i64,
    /// `co_filename` (a `str`).
    pub filename: Value,
    /// `co_name` (a `str`).
    pub name: Value,
    /// `co_qualname` (a `str`).
    pub qualname: Value,
    /// The 18 `types.CodeType` fields as its attributes report them (a tuple).
    pub fields: Value,
}

/// The `SystemError` a stand-in raises when it runs.
const STAND_IN_MESSAGE: &str = "code object without x2 bytecode cannot be executed";

/// The `co_flags` bits that decide a frame's layout and a call's protocol.
const STAND_IN_LAYOUT_FLAGS: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x20 | 0x80 | 0x200;

/// A code object built from metadata without x2 bytecode.
///
/// It is what `types.CodeType(...)` with empty bytecode, `PyCode_NewEmpty` and
/// `PyUnstable_Code_New*` make (Cython creates such code objects to carry names, files and
/// lines for functions and tracebacks).
///
/// The code is a compiled `def` with the requested parameters whose body raises
/// `SystemError` (CPython cannot run such code either); every position is `first_line`, so
/// frames and traceback entries made for it show that line; its attributes report `fields`
/// ([`Code::stand_in`]).
///
/// # Errors
/// Compilation or allocation failure.
pub fn new_stand_in(vm: &mut VmThread, spec: &StandIn) -> PyResult<Gc<Code>> {
    let source = stand_in_source(spec);
    let mut module = crate::source::compile(
        vm,
        source.as_bytes(),
        "<code>",
        &compiler::Options::default(),
    )?;
    let Some(mut unit) = module.children.pop() else {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "the stand-in code has no function"));
    };
    let line = u32::try_from(spec.first_line).unwrap_or(0);
    for entry in &mut unit.positions {
        entry.location = Location::line(line);
    }
    unit.first_line = line;
    let code = load(vm, &unit)?;
    let changes = CodeReplace {
        name: Some(spec.name),
        qualname: Some(spec.qualname),
        filename: Some(spec.filename),
        first_line: Some(line),
        flags: Some((spec.flags & !STAND_IN_LAYOUT_FLAGS) | (code.flags() & STAND_IN_LAYOUT_FLAGS)),
        ..CodeReplace::default()
    };
    let copy = replace(vm, code, &changes)?;
    copy.stand_in.set(&vm.rt, copy, spec.fields);
    Ok(copy)
}

/// The string constant of [`VECTORCALL_SOURCE`] that [`new_vectorcall_trampoline`] replaces.
const VECTORCALL_SENTINEL: &str = "__x2_vectorcall__";

/// The body of a vectorcall trampoline: every argument packed and passed on.
const VECTORCALL_SOURCE: &str =
    "def _(*args, **kwargs):\n    callee = '__x2_vectorcall__'\n    return callee(args, kwargs)\n";

/// The code a function runs once `PyFunction_SetVectorcall` gave it a C entry (ADR 0059):
/// `def _(*args, **kwargs): return callee(args, kwargs)`, named, placed and numbered like
/// `shown` (every position is its first line), so frames made for it read like the function.
///
/// # Errors
/// Compilation or allocation failure.
pub fn new_vectorcall_trampoline(
    vm: &mut VmThread,
    shown: Gc<Code>,
    callee: Value,
) -> PyResult<Gc<Code>> {
    let mut module = crate::source::compile(
        vm,
        VECTORCALL_SOURCE.as_bytes(),
        "<vectorcall>",
        &compiler::Options::default(),
    )?;
    let Some(mut unit) = module.children.pop() else {
        return Err(vm
            .rt
            .raise(Exc::SystemError, "the vectorcall trampoline has no function"));
    };
    let line = shown.first_line();
    for entry in &mut unit.positions {
        entry.location = Location::line(line);
    }
    unit.first_line = line;
    let code = load(vm, &unit)?;
    let index = code
        .consts()
        .iter()
        .position(|&value| {
            Gc::<Str>::downcast(value).is_some_and(|text| text.to_string() == VECTORCALL_SENTINEL)
        })
        .expect("the trampoline names its callee");
    let consts = tuple::from_slice(&mut vm.rt, &[callee])?;
    let changes = CodeReplace {
        name: Some(shown.name()),
        qualname: Some(shown.qualname()),
        filename: Some(shown.filename()),
        first_line: Some(line),
        consts: Some((consts, vec![index])),
        ..CodeReplace::default()
    };
    replace(vm, code, &changes)
}

/// The source of a stand-in: a `def` with placeholder parameters of the requested shape whose
/// body raises `SystemError`.
fn stand_in_source(spec: &StandIn) -> String {
    let mut params = Vec::new();
    for index in 0..spec.argcount {
        params.push(format!("_{index}"));
        if index + 1 == spec.posonly {
            params.push("/".to_owned());
        }
    }
    if spec.flags & 0x4 != 0 {
        params.push("*_args".to_owned());
    } else if spec.kwonly != 0 {
        params.push("*".to_owned());
    }
    for index in 0..spec.kwonly {
        params.push(format!("_k{index}"));
    }
    if spec.flags & 0x8 != 0 {
        params.push("**_kwargs".to_owned());
    }
    let keyword = if spec.flags & (0x80 | 0x200) != 0 {
        "async def"
    } else {
        "def"
    };
    let generator = if spec.flags & (0x20 | 0x200) != 0 {
        "; yield"
    } else {
        ""
    };
    let params = params.join(", ");
    format!("{keyword} _({params}): raise SystemError('{STAND_IN_MESSAGE}'){generator}\n")
}
