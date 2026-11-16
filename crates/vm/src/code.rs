//! The `code` object family (PLAN.md §2.6 "Code object") and its materialisation from a
//! compiler [`CodeUnit`] (codegen.md §1.3, §1.4).
//!
//! # Layout
//!
//! A [`Code`] is a fixed-size heap object whose tables live in out-of-line buffers it owns:
//!
//! - `canon`: the canonical instruction words, immutable after loading. The verifier, the
//!   disassembler, a cache file and a future JIT read these (§2.10 item 1).
//! - `words`: the execution copy the drivers run. Quickening (Phase 6) rewrites only the
//!   opcode byte of a first word, within its family. Every PC the interpreter stores (frame
//!   `ret` words, `th.pc`, generator resume points) points into this copy; [`Code::pc_of`]
//!   turns such a pointer into the word offset the tables use.
//! - the **K block**: [`KBlockHeader`] (six words) followed by the constants. `KBASE` points
//!   at `K[0]`, so the fixed negative slots are `kbase[-6]` the code object itself,
//!   `kbase[-5]` the attribute-site array, `[-4]` global sites, `[-3]` call sites,
//!   `[-2]` item sites, `[-1]` iterator sites. A handler reaches its code and every cache
//!   from the `kbase` register with one or two loads.
//! - the five per-kind inline-cache arrays, indexed by an instruction's site operand. Each
//!   record has an immutable part filled here (the interned name, the `CALL_KW` names tuple,
//!   the iterator site kind) and a mutable part (`guard`, `aux`, `cached`) reserved for
//!   Phase 6 guards. Records may hold object pointers in `cached`; the code traces them.
//! - the exception table, the position table, `loops` (loop-header PCs) and `hot` (one `u16`
//!   counter for function entry, then one per loop header; zero and unused before Phase 9).
//! - `slot_names` and `cells`, for error messages, closures and frame introspection.
//!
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

use abi::{GcHeader, Ins, ObjKind, St, Value};
use compiler::{
    CellDesc, CodeFlags, CodeUnit, ConstIdx, Constant, ExceptionEntry, FunctionInputs,
    FunctionSpec, Int, Intrinsic, IterSite, Location, NameIdx, PositionEntry,
};
use frontend::ast::PyString;
use gc::Tracer;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, ValueCell, bytes, call,
    complex, int, intern, release_buffer, slice as slice_object, string,
};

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
pub const KBLOCK_HEADER_WORDS: usize = 6;

/// The fixed negative slots of the K block (PLAN.md §2.6): `kbase[-6] .. kbase[-1]`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KBlockHeader {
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
    /// module namespace's `keys_version`.
    pub aux_version: u32,
    /// The method function or class attribute value; traced; `None` when empty.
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

/// The number of receiver types a `LOAD_ATTR_POLY` site serves.
pub const POLY_WAYS: usize = 4;

/// One `LOAD_ATTR_POLY` entry: a monomorphic plan (`LOAD_ATTR_SLOT`, `LOAD_ATTR_DICT` or an
/// instance `LOAD_ATTR_CLASS`) for receivers whose type version is `type_version`.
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
    /// The plan's `cached` value; traced.
    pub cached: Value,
}

/// The entries of a `LOAD_ATTR_POLY` site: the first `len` are in use.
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
    /// The cached callee (function, native function or class object); traced; `None` when
    /// empty.
    pub cached: Value,
    /// Class calls: the class's `Type.version` (0 when cold).
    pub class_version: u32,
    /// Class calls: the Python `__init__` the class call runs (`CONT_INIT`); traced; `None`
    /// when cold.
    pub init: Value,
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
    /// Copies `items` into a fresh buffer and publishes it. Allocates outside the heap, so
    /// it never collects.
    fn fill(&self, rt: &mut Rt, items: &[T]) -> PyResult<()> {
        let Ok(len) = u32::try_from(items.len()) else {
            return Err(rt.raise(Exc::SystemError, "code object table too large"));
        };
        let buffer = rt.buffer_alloc::<T>(items.len())?;
        // SAFETY: the fresh buffer has room for `items.len()` elements.
        unsafe {
            buffer
                .as_ptr()
                .copy_from_nonoverlapping(items.as_ptr(), items.len());
        };
        self.ptr.set(buffer.as_ptr());
        self.len.set(len);
        Ok(())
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

    /// Frees the buffer; returns the bytes freed.
    ///
    /// # Safety
    /// Called once, from the owner's release.
    unsafe fn release(&self) -> usize {
        match NonNull::new(self.ptr.get()) {
            // SAFETY: allocated by `fill` with exactly `len` elements.
            Some(buffer) => unsafe { release_buffer(buffer, self.len()) },
            None => 0,
        }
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
    canon: Table<Ins>,
    words: Table<Ins>,
    kblock: Cell<*mut Value>,
    nconsts: Cell<u32>,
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
        ]);
        tracer.values(self.consts());
        for site in self.attr.as_slice() {
            tracer.values(&[site.name, site.cached]);
            // SAFETY: a non-null `poly` is this site's live entry buffer.
            if let Some(poly) = unsafe { site.poly.as_ref() } {
                for entry in &poly.entries[..poly.len as usize] {
                    tracer.value(entry.cached);
                }
            }
        }
        for site in self.global.as_slice() {
            tracer.value(site.name);
        }
        for site in self.call.as_slice() {
            tracer.values(&[site.kwnames, site.cached, site.init]);
        }
    }

    unsafe fn release(&self) -> usize {
        let kblock = match NonNull::new(self.kblock.get()) {
            // SAFETY: allocated by `load` with the header words plus `nconsts` constants.
            Some(kblock) => unsafe {
                release_buffer(kblock, KBLOCK_HEADER_WORDS + self.nconsts.get() as usize)
            },
            None => 0,
        };
        let poly: usize = self
            .attr
            .as_slice()
            .iter()
            .filter_map(|site| NonNull::new(site.poly))
            // SAFETY: allocated by the attribute slice with one `PolyAttr`, released once here.
            .map(|poly| unsafe { release_buffer(poly, 1) })
            .sum();
        // SAFETY: each table is released once, here.
        unsafe {
            poly + kblock
                + self.canon.release()
                + self.words.release()
                + self.attr.release()
                + self.global.release()
                + self.call.release()
                + self.item.release()
                + self.iter.release()
                + self.slot_names.release()
                + self.cells.release()
                + self.exceptions.release()
                + self.live_tops_narrow.release()
                + self.live_tops_wide.release()
                + self.positions.release()
                + self.loops.release()
                + self.hot.release()
        }
    }
}

impl Code {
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

    /// Hot counters: `[0]` for function entry, `[1 + i]` for `loops()[i]`. Reserved for
    /// Phase 9; zero until then.
    #[inline]
    pub const fn hot(&self) -> *mut u16 {
        self.hot.as_ptr()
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
            rt.type_name(filename)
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

/// The running frame's code object, from `kbase[-6]`.
///
/// # Safety
/// As [`kblock_header`].
#[inline(always)]
pub const unsafe fn running_code(st: &St) -> Gc<Code> {
    // SAFETY: `kbase[-6]` is the code object's own value (caller contract).
    unsafe {
        Gc::from_header(NonNull::new_unchecked(
            kblock_header(st.kbase).code.as_ptr::<GcHeader>(),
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
pub fn load(vm: &mut VmThread, unit: &CodeUnit) -> PyResult<Gc<Code>> {
    let ty = vm.rt.ty(BuiltinType::Code);
    let code = vm.rt.alloc::<Code>(ty, size_of::<Code>())?;
    set_scalars(code, unit);
    let rt = &mut vm.rt;
    code.canon.fill(rt, &unit.code)?;
    code.words.fill(rt, &unit.code)?;
    code.slot_names.fill(rt, &unit.slot_names)?;
    code.cells.fill(rt, &unit.cells)?;
    code.exceptions.fill(rt, &unit.exceptions)?;
    if u8::try_from(unit.framesize).is_ok() {
        let narrow: Vec<u8> = unit.live_tops.iter().map(|&top| top as u8).collect();
        code.live_tops_narrow.fill(rt, &narrow)?;
    } else {
        code.live_tops_wide.fill(rt, &unit.live_tops)?;
    }
    code.positions.fill(rt, &unit.positions)?;
    code.loops.fill(rt, &unit.loops)?;
    code.hot.fill(rt, &vec![0; unit.loops.len() + 1])?;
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
    alloc_kblock(rt, code, unit.consts.len())?;
    for (index, constant) in unit.consts.iter().enumerate() {
        let value = constant_value(vm, code, unit, constant)?;
        Code::set_const(code, &vm.rt, index, value);
    }
    let state = SiteState::cold(vm.config().quicken);
    fill_sites(&mut vm.rt, code, unit, state)?;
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

/// Allocates the K block with every constant `None` and publishes it; the cache pointers
/// are filled by [`fill_sites`].
fn alloc_kblock(rt: &mut Rt, code: Gc<Code>, nconsts: usize) -> PyResult<()> {
    let Ok(count) = u32::try_from(nconsts) else {
        return Err(rt.raise(Exc::SystemError, "too many constants in one code object"));
    };
    let kblock = rt
        .buffer_alloc::<Value>(KBLOCK_HEADER_WORDS + nconsts)?
        .as_ptr();
    let header = KBlockHeader {
        code: code.value(rt),
        attr: null_mut(),
        global: null_mut(),
        call: null_mut(),
        item: null_mut(),
        iter: null_mut(),
    };
    // SAFETY: the fresh buffer has room for the header and `nconsts` values, and is 8-byte
    // aligned like the header.
    unsafe {
        kblock.cast::<KBlockHeader>().write(header);
        for index in 0..nconsts {
            kblock.add(KBLOCK_HEADER_WORDS + index).write(Value::NONE);
        }
    }
    code.kblock.set(kblock);
    code.nconsts.set(count);
    Ok(())
}

/// Builds the five cache arrays and points the K block header at them.
fn fill_sites(rt: &mut Rt, code: Gc<Code>, unit: &CodeUnit, state: SiteState) -> PyResult<()> {
    let sites = &unit.sites;
    let attr: Vec<AttrCache> = sites
        .attr
        .iter()
        .map(|&name| AttrCache::new(code.name_at(name), state))
        .collect();
    let global: Vec<GlobalCache> = sites
        .global
        .iter()
        .map(|&name| GlobalCache::new(code.name_at(name), state))
        .collect();
    let call: Vec<CallCache> = sites
        .call
        .iter()
        .map(|site| {
            CallCache::new(
                site.kwnames
                    .map_or(Value::NONE, |index| code.consts()[index.index()]),
                state,
            )
        })
        .collect();
    let item = vec![ItemCache { state, aux: 0 }; sites.item as usize];
    let iter: Vec<IterCache> = sites
        .iter
        .iter()
        .map(|&site| IterCache { site, state })
        .collect();
    // The names and keyword tuples in these vectors are also held by the code's names tuple
    // and K block, and `fill` allocates outside the heap, so nothing here can be collected.
    code.attr.fill(rt, &attr)?;
    code.global.fill(rt, &global)?;
    code.call.fill(rt, &call)?;
    code.item.fill(rt, &item)?;
    code.iter.fill(rt, &iter)?;
    rt.barrier(code);
    let header = code.kblock_header();
    // SAFETY: the K block was published by `alloc_kblock` and nothing else references its
    // header while the code is being loaded.
    unsafe {
        (*header).attr = code.attr.as_ptr();
        (*header).global = code.global.as_ptr();
        (*header).call = code.call.as_ptr();
        (*header).item = code.item.as_ptr();
        (*header).iter = code.iter.as_ptr();
    }
    Ok(())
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
