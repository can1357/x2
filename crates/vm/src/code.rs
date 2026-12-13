//! The `code` object family and its materialisation from a
//! compiler [`CodeUnit`] (codegen.md §1.3, §1.4); [`to_unit`] goes back (`marshal`).
//!
//! # Layout
//!
//! A [`Code`] is a fixed-size heap object whose tables live in two blocks it owns, each one
//! exact-size allocation ([`build_block`], [`materialise`]); its `Table` fields are views:
//!
//! - **The block** is built by [`prepare`] or at root load. Child constants start as code
//!   objects with the frame shape and names, but without a block. Each retains its backing
//!   compiler tree or indexed blob (with its shared string table) until prepared.
//!   The block contains:
//!   - the **K block**: [`KBlockHeader`] followed by the constants. `KBASE` points at `K[0]`,
//!     with `kbase[-10]` the optional JS binary side table, `kbase[-9]` the baseline record,
//!     `kbase[-8]` the hot-counter slot
//!     mask and the function-entry counter, `kbase[-7]` the hot loop slots, `kbase[-6]` the
//!     code object itself, `kbase[-5]` the attribute-site array, `[-4]` global sites, `[-3]`
//!     call sites, `[-2]` item sites, `[-1]` iterator sites. A handler reaches its code and
//!     every cache from the `kbase` register with one or two loads.
//!   - `words`: the execution copy the drivers run. Quickening rewrites only the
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
//!   name, the keyword names tuple, the iterator site kind) and a mutable part (`guard`,
//!   `aux`, `cached`) for the inline-cache guards. Records may hold object pointers in `cached`;
//!   the code traces those not guarded by a type or class version (a version-guarded plan's
//!   objects are reachable from its live type while the version matches, so a site never
//!   keeps a class alive). Before the first run the site accessors are empty and the K block
//!   header's cache pointers are null; the descriptor accessors ([`Code::attr_name`] & co.)
//!   work from the moment the load block is prepared.
//! - **The canonical instruction words** ([`Code::canon`], never quickened; the verifier,
//!   the disassembler, `co_code`, the analyses and the JIT read them) end the cache block.
//!   Until the first run they equal the execution copy but for its [`LAZY_ENTRY`] byte, so
//!   `materialise` copies them from it then; a reader of code that never ran makes the
//!   cache block with only them in it, which `materialise` completes later. The code of
//!   the functions that never run holds one copy of its instructions (−0.43 MB after
//!   `import asyncio`).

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
//! | `co_consts` | [`Code::consts`] without private function, dict or intrinsic descriptors; class patterns show their keyword tuples |
//! | `co_stacksize` | [`Code::framesize`] |
//! | `co_code` | NOP-wrapped canonical words and position-based execution tables (ADR 0011) |
//! | `co_linetable`, `co_lines()`, `co_positions()` | Shown source positions, one per code word |
//! | `__repr__` | `<code object NAME at 0x…, file "FILE", line N>` |
//!
//! Code objects compare and hash by their visible fields.

use core::alloc::Layout;
use core::cell::{Cell, OnceCell};
use core::marker::PhantomData;
use core::ptr::{NonNull, null, null_mut};
use core::slice;
use std::alloc;
use std::borrow::Cow;
use std::sync::Arc;

use abi::{GcHeader, Ins, ObjKind, Op, St, Thread, Value};
use compiler::cache::{Blob, CachedStr, ConstView, NarrowPosition, Record, Records, UnitView};
use compiler::{
    CallSite, CellDesc, CellSource, CodeFlags, CodeUnit, ConstIdx, Constant, ExceptionEntry,
    FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite, LiveCode, LiveSets, Location, NameIdx,
    MembershipRegion, PositionEntry, VirtualTuple,
};
use gc::Tracer;
use objects::dict::Dict;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, ValueCell, bytes, call,
    complex, dict, int, intern, release_buffer, slice as slice_object, string, unit_to_abi,
};

pub mod listing;
mod js_entry_pair;
pub(crate) use js_entry_pair::plan as js_entry_pair_plan;
pub(crate) mod image;
mod twin;
mod unit;
pub(crate) mod wire;

pub use twin::{Retained, cpython_code, keep_sources, keeps_sources, retain};
pub use unit::to_unit;
pub use wire::opaque_code;

use crate::hot;
use crate::jit_api::EntrySlot;
use crate::quicken::{COLD, DISABLED};
use crate::scratch::rooted;
use crate::source::BlobImage;
use crate::state::{Quicken, VmThread};

/// `co_flags` bit `types.coroutine` sets at run time (CPython's `CO_ITERABLE_COROUTINE`).
pub const CO_ITERABLE_COROUTINE: u32 = 0x100;

/// Tier controls a program sets on one code object (`bun:jsc`'s `noFTL`, `noInline` and
/// `noOSRExitFuzzing`); the JIT engine and the baseline tier read them.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct JitPolicy(pub u8);

impl JitPolicy {
    /// No trace is anchored in this code: it runs in the interpreter and the baseline tier.
    pub const NO_TRACE: Self = Self(1);
    /// Recordings do not inline calls of this code into another code's trace.
    pub const NO_INLINE: Self = Self(2);
    /// `--deopt-stress` leaves this code's baseline call sites alone.
    pub const NO_DEOPT_STRESS: Self = Self(4);
    /// An explicit loop trip, capture installation, or IR edit manages this code's
    /// traces. Keep its ordinary counter/trace edges instead of bypassing nested loops.
    pub const MANAGED_LOOP_TRACES: Self = Self(16);
    /// Trusted self-hosted implementation of a native builtin. Its scaffolding
    /// is not a guest call site and does not count toward Error.stackTraceLimit.
    pub(crate) const NATIVE_BUILTIN: Self = Self(8);
    /// Every loop of this code runs a few iterations, counted at its header (the array
    /// window bodies): a recording of any kind unrolls them rather than stopping there.
    pub const BOUNDED_LOOPS: Self = Self(32);

    /// Whether every bit of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// [`Code::docstring_index`] of code without a docstring.
pub const NO_DOCSTRING: u32 = u32::MAX;

/// `Code::locals_slot` of optimized code (stored form).
const NO_LOCALS_SLOT: u8 = u8::MAX;

/// Words of [`KBlockHeader`], below `K[0]`.
pub const KBLOCK_HEADER_WORDS: usize = size_of::<KBlockHeader>() / size_of::<Value>();

/// The K-block slot of the baseline tier's code record, relative to `KBASE`.
pub const KBASE_BASELINE_SLOT: isize = -9;

/// The fixed header below the K block's constants.
///
/// The numbered negative slots below describe the 64-bit native JIT ABI; the interpreter
/// accesses these fields by name and stores native pointers at the host pointer width.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KBlockHeader {
    /// `kbase[-14]`: the entry word, the first of the execution copy (`ENTER`). A call
    /// reaches it and the arities below through the callee function's `KBASE`; the header
    /// an unlinked function points at ([`unlinked_kbase`]) has none.
    pub entry: *const Ins,
    /// `kbase[-13]`, bits 0..16: the positional count the exact-arity call path accepts
    /// from a plain call (F7), or [`NO_FAST_ARITY`] (always for `CodeFlags::JS_THIS` code,
    /// whose plain call binds `this` through the binder).
    pub fast_arity: u16,
    /// `kbase[-13]`, bits 16..32: the count that path accepts from a call that supplies a
    /// receiver first, or [`NO_FAST_ARITY`].
    pub receiver_arity: u16,
    reserved: u32,
    /// `kbase[-12]`, `kbase[-11]`: the live tops of the two `YIELD`s that last suspended this
    /// code ([`cached_yield_top`]), each `pc << 32 | live_top(pc)`; [`NO_YIELD_TOP`] when
    /// empty. Handlers fill them ([`Code::yield_live_top`]); untraced, never copied.
    pub yield_tops: [u64; 2],
    /// `kbase[-10]`: JavaScript binary actions, biased by the first site's absolute PC index.
    /// Null when the code has no specialisable binary operator.
    js_bin: *mut JsBinSite,
    /// `kbase[-9]`: the baseline tier's record of this code's machine code
    /// (docs/design/baseline-tier.md §3), null when it has none; untraced, never copied.
    pub baseline: *const u8,
    /// `kbase[-8]`, low half: the loop-slot mask of the hot counters (number of loop slots
    /// minus one).
    pub hot_mask: u32,
    /// `kbase[-8]`, bits 32..48: the function-entry hot counter ([`crate::hot`]).
    pub hot_entry: u16,
    /// `kbase[-8]`, bits 48..64: the MiB the heap had allocated, modulo 2^16, when the hot
    /// counters were armed (the block was built): where their first counts start
    /// ([`Code::counters_armed_mib`]).
    pub hot_armed_mib: u16,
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

const _: () = assert!(size_of::<KBlockHeader>().is_multiple_of(size_of::<Value>()));
#[cfg(target_pointer_width = "64")]
const _: () = assert!(KBLOCK_HEADER_WORDS == 14);

/// An empty [`KBlockHeader::yield_tops`] entry: its PC half, `u32::MAX`, is no instruction's
/// (word offsets are below the `u32` word count).
pub const NO_YIELD_TOP: u64 = u64::MAX;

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
    /// A cold site: let one-shot code run without attempting specialization.
    const fn cold(mode: Quicken) -> Self {
        Self {
            counter: if matches!(mode, Quicken::Off) {
                DISABLED
            } else {
                COLD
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
            #[cfg(not(target_family = "wasm"))]
            method_call_span: 0,
            type_addr: 0,
            poly: null_mut(),
            js: null_mut(),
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
    /// Inline-value index, field index, `NoDict` field (`u32::MAX`: none), module entry
    /// index, a class receiver's version (a `LOAD_METHOD_FUNC` class-receiver plan), or on a
    /// JS method site with a holder guard the holder's kind, by form.
    pub index: u32,
    /// A second version: a user descriptor class's, a class's (`LOAD_ATTR_CLASS`), or a
    /// module namespace's `keys_version`.
    /// `LOAD_METHOD_FUNC`: 0 for a method, 1 / 2 for a `staticmethod` / `classmethod` found
    /// on an instance's type, or bit 31 set for a class receiver (`cls.name(…)`), its low
    /// bits saying how the call takes the cached value.
    /// Field plans (`LOAD_ATTR_SLOT`, `STORE_ATTR_SLOT`):
    /// 1 for an `Instance`-family receiver (unchecked field access), 0 otherwise.
    /// On a JS named-load site, zero or the first way's string-slot/PLAIN_TABLE guard; on a
    /// JS method site the same, or with a nonzero `type_addr` the keys version of the dict
    /// holding the first way's method (`js_cache::mirror_first_way`).
    pub aux_version: u32,
    /// The method function or class attribute value, or the builtin prototype holding a JS
    /// method site's method; `None` when empty. Untraced while `type_version` guards it
    /// (read only after the guard matched the live receiver).
    pub cached: Value,
    /// The opcode byte of the last monomorphic plan written here (0: none), so a later
    /// specialisation for another type can keep it as a `LOAD_ATTR_POLY` entry.
    pub form: u8,
    /// `JS_LOAD_METHOD` only: canonical word distance to a narrow `CALL_METHOD` fed by
    /// this load and pure argument staging, or zero. Never caches a callee or an opcode.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) method_call_span: u8,
    /// The address of the receiver type the last load plan was written for (compared, never
    /// dereferenced: a re-specialisation for the same type replaces its entry, ADR 0018).
    /// On a JS method site with a holder guard (`aux_version`): the address of the method's
    /// value slot in the holder, read only while that guard matches.
    pub type_addr: usize,
    /// `LOAD_ATTR_POLY`'s entries, allocated at the site's first polymorphic specialisation
    /// and released with the code; null before.
    pub poly: *mut PolyAttr,
    /// The independent JavaScript action buffer (null before its first specialisation).
    pub(crate) js: *mut crate::ops::js_cache::JsCache,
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
    /// The exact tuple of interned keyword names, or `None` (immutable).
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

/// Pins a string-key entry index, never a pointer into a particular dict's storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DictGuard {
    Shape(u16),
    StringSlots(u16),
    Keys(u32),
}

impl DictGuard {
    pub(crate) fn new(rt: &mut Rt, map: Gc<Dict>) -> Option<Self> {
        let shape = map.shape.get();
        if shape != 0 {
            return Some(Self::Shape(shape));
        }
        let version = dict::keys_version(rt, map);
        (version != 0).then_some(Self::Keys(version))
    }

    #[inline(always)]
    pub(crate) fn matches(self, map: Gc<Dict>) -> bool {
        match self {
            Self::Shape(shape) => shape == map.shape.get(),
            Self::StringSlots(shape) => shape == map.shape.strings(),
            Self::Keys(version) => version == map.keys_version.get(),
        }
    }

    /// Reads the current receiver's slot without rediscovering its physical representation.
    ///
    /// # Safety
    /// `index` must have been cached under this guard, which still matches `map`.
    #[inline(always)]
    pub(crate) unsafe fn value_at(self, map: Gc<Dict>, index: u32) -> Value {
        // SAFETY: a matching shape pins an inline slot, a keys version pins a live entry.
        unsafe {
            match self {
                Self::Shape(_) | Self::StringSlots(_) => dict::inline_value_at(map, index),
                Self::Keys(_) => dict::value_at(map, index),
            }
        }
    }
}

/// A subscript site (`GET_ITEM`, `SET_ITEM`, `DEL_ITEM`, `GET_ITEM_K`, `SET_ITEM_K`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ItemCache {
    /// Quickening state.
    pub state: SiteState,
    /// For a `GET_ITEM`/`SET_ITEM` right after a narrow `BUILD_SLICE` keyed by it: whether
    /// that slice register is dead after the subscript (memoised by the slice fusion in
    /// `ops::data::containers`; 0 until decided). On a constant-key site with a dict
    /// guard this is the guarded entry index. The verifier assigns each site to one PC.
    /// On a JS element load or store, 1 denotes a monomorphic exact-array index plan, 2 a
    /// monomorphic string index plan (loads only) and 3 a monomorphic dict entry plan.
    pub aux: u32,
    /// Constant-string subscript guard. Holds no GC references.
    pub(crate) dict: Option<DictGuard>,
    /// The independent JavaScript action buffer (null before its first specialisation).
    pub(crate) js: *mut crate::ops::js_cache::JsCache,
}

impl ItemCache {
    /// On a constant-key site, returns the live entry for that key in `map`.
    /// The interpreter and baseline reload its value from the current receiver.
    #[inline(always)]
    pub fn dict_index(&self, map: Gc<Dict>) -> Option<u32> {
        self.dict
            .filter(|guard| guard.matches(map))
            .map(|_| self.aux)
    }
}

/// A PC-indexed binary site; the action is an operand-kind plan, not an opcode byte.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct JsBinSite {
    pub(crate) state: SiteState,
    pub(crate) action: crate::ops::js_cache::BinaryAction,
}

/// An iterator site (`GET_ITER`, `ITER_NEXT`, `GET_AITER`, `AITER_NEXT`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IterCache {
    /// What the site iterates for (`for`, `async for`, `yield from`; immutable).
    pub site: IterSite,
    /// For an `ITER_NEXT_NATIVE` site: whether its item register is a dead temporary after
    /// the `UNPACK` at the loop body. For `AITER_NEXT`, whether its delegation sequence
    /// can be fused. 0 until decided, 1 eligible, 2 ineligible; 3 denotes a
    /// JS entry-binding plan in `native_version`, not a Python `UNPACK`.
    pub fusion: u8,
    /// Quickening state.
    pub state: SiteState,
    /// Type version for a plain native next body. For `fusion == 3` instead: the
    /// checked pair of local slots and header-to-body displacement of a JS loop.
    pub native_version: u32,
}

/// An array owned by a code object inside one of its blocks, kept as its byte offset there
/// and its length (eight bytes, so the code object stays small); empty until placed.
#[repr(C)]
#[derive(Debug)]
pub struct Table<T> {
    offset: Cell<u32>,
    len: Cell<u32>,
    element: PhantomData<T>,
}

impl<T> Table<T> {
    /// Empties the table (its block is gone).
    fn clear(&self) {
        self.offset.set(0);
        self.len.set(0);
    }
}

impl<T: Copy> Table<T> {
    /// Writes `len` elements from `items` at byte `offset` of a block its code owns
    /// ([`Planner`]) and publishes them.
    ///
    /// # Safety
    /// `block + offset` is aligned for `T` and has room for `len` elements inside a live
    /// block of the owning code; `items` yields at least `len` elements; `offset` and `len`
    /// fit `u32` (the planner checked).
    unsafe fn place(
        &self,
        block: *mut u8,
        offset: usize,
        len: usize,
        items: impl IntoIterator<Item = T>,
    ) {
        // SAFETY: caller contract.
        let first = unsafe { block.add(offset) }.cast::<T>();
        // `for_each`, not a loop over `next`: a chained source (`Part::iter`) runs as two
        // tight loops.
        items
            .into_iter()
            .take(len)
            .enumerate()
            .for_each(|(index, item)| {
                // SAFETY: caller contract: `index < len`.
                unsafe { first.add(index).write(item) };
            });
        self.offset.set(offset as u32);
        self.len.set(len as u32);
    }

    /// [`Self::place`] from `bytes`, the encoding of `len` elements that is also their
    /// in-memory representation: one block move.
    ///
    /// # Safety
    /// As [`Self::place`]; `bytes` holds `len * size_of::<T>()` bytes forming `len` valid
    /// `T`s.
    unsafe fn place_bytes(&self, block: *mut u8, offset: usize, len: usize, bytes: &[u8]) {
        debug_assert_eq!(bytes.len(), len * size_of::<T>());
        // SAFETY: caller contract; a byte copy needs no alignment of the source.
        unsafe { block.add(offset).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        self.offset.set(offset as u32);
        self.len.set(len as u32);
    }

    /// The elements, in the block starting at `base`.
    ///
    /// # Safety
    /// Unless the table is empty, `base` is the block it was placed in.
    #[inline]
    const unsafe fn as_slice(&self, base: *const Value) -> &[T] {
        let len = self.len.get() as usize;
        if len == 0 {
            return &[];
        }
        // SAFETY: caller contract: a placed table holds `len` initialised elements at
        // `offset` of its block, which lives as long as the owning code, which `self` borrows.
        unsafe { slice::from_raw_parts(base.byte_add(self.offset.get() as usize).cast::<T>(), len) }
    }

    /// The first element, for in-place updates (caches, counters); null when empty.
    ///
    /// # Safety
    /// As [`Self::as_slice`].
    #[inline(always)]
    const unsafe fn as_ptr(&self, base: *const Value) -> *mut T {
        if self.len.get() == 0 {
            return null_mut();
        }
        // SAFETY: caller contract: the offset lies inside the block at `base`.
        unsafe { base.byte_add(self.offset.get() as usize) }
            .cast::<T>()
            .cast_mut()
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

impl<T> Table<T> {
    /// A table not placed yet.
    const EMPTY: Self = Self { offset: Cell::new(0), len: Cell::new(0), element: PhantomData };
}

/// The descriptors of the tables in a code object's load block, kept at the end of that block
/// ([`build_block`], [`Code::block_tables`]) rather than in the object: most code objects of a
/// program are never prepared (functions that never run), and theirs would all be empty.
#[repr(C, align(8))]
struct BlockTables {
    /// The name of each attribute site (immutable descriptors the cache arrays are built from).
    attr_names: Table<NameIdx>,
    /// The attribute sites that define a class field (`compiler::Sites::fields`), ascending.
    field_sites: Table<u32>,
    /// The name of each global site.
    global_names: Table<NameIdx>,
    /// The `KwNames` constant of each call site, or [`NO_KWNAMES`].
    call_kwnames: Table<u32>,
    /// What each iterator site iterates for.
    iter_kinds: Table<IterSite>,
    slot_names: Table<NameIdx>,
    virtual_tuples: Table<VirtualTuple>,
    membership: Table<MembershipRegion>,
    exceptions: Table<ExceptionEntry>,
    /// The live tops: one byte per word when `framesize` fits a byte, else two
    /// ([`Self::live_tops_wide`] views the same table).
    live_tops_narrow: Table<u8>,
    /// The position runs; `narrow_positions` selects the entry layout.
    positions: Table<PositionEntry>,
    loops: Table<u32>,
    hot: Table<u16>,
}

impl BlockTables {
    const EMPTY: Self = Self {
        attr_names: Table::EMPTY,
        field_sites: Table::EMPTY,
        global_names: Table::EMPTY,
        call_kwnames: Table::EMPTY,
        iter_kinds: Table::EMPTY,
        slot_names: Table::EMPTY,
        virtual_tuples: Table::EMPTY,
        membership: Table::EMPTY,
        exceptions: Table::EMPTY,
        live_tops_narrow: Table::EMPTY,
        positions: Table::EMPTY,
        loops: Table::EMPTY,
        hot: Table::EMPTY,
    };

    /// The live-tops table read as two bytes per word, for code whose `framesize` does not
    /// fit a byte.
    const fn live_tops_wide(&self) -> &Table<u16> {
        // SAFETY: `Table` is `#[repr(C)]` with an offset, a length and a zero-sized marker,
        // so its layout does not depend on the element type.
        unsafe { &*(&raw const self.live_tops_narrow).cast::<Table<u16>>() }
    }

    /// The position table read as narrow runs.
    const fn narrow_position_table(&self) -> &Table<NarrowPosition> {
        // SAFETY: `Table<T>` has the same layout for any `T`. Its element type is
        // used only when writing/reading the entries in the separate load block.
        unsafe { &*(&raw const self.positions).cast::<Table<NarrowPosition>>() }
    }
}

/// The tables of a code object without a load block: all empty, never placed.
struct NoBlockTables(BlockTables);

// SAFETY: never written: tables are placed only in a load block's own `BlockTables`.
unsafe impl Sync for NoBlockTables {}

static NO_BLOCK_TABLES: NoBlockTables = NoBlockTables(BlockTables::EMPTY);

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
///
/// Fields are ordered by alignment, so the object fits the 240-byte size class; the
/// descriptors of its load block's tables live in that block ([`BlockTables`]).
#[repr(C)]
pub struct Code {
    header: GcHeader,
    argcount: Cell<u32>,
    nlocals: Cell<u32>,
    framesize: Cell<u32>,
    param_count: Cell<u32>,
    first_line: Cell<u32>,
    flags: Cell<u32>,
    docstring: Cell<u32>,
    /// The size of `block` in `Value` words.
    block_words: Cell<u32>,
    /// The size of `sites` in `Value` words.
    sites_words: Cell<u32>,
    /// Number of subscript sites.
    item_count: Cell<u32>,
    nconsts: Cell<u32>,
    /// The index mask of `jit_loops` (its length minus one).
    jit_loops_mask: Cell<u32>,
    /// `SiteState::counter` of a cold site of this code ([`crate::quicken::COLD`], or
    /// `DISABLED` under `--no-quicken`).
    cold_counter: Cell<u16>,
    /// Parameter counts fit 16 bits: a frame holds at most 4095 arguments.
    posonly: Cell<u16>,
    kwonly: Cell<u16>,
    param_base: Cell<u8>,
    locals_slot: Cell<u8>,
    canon_words: Cell<u32>,
    blob_unit: Cell<u32>,
    /// [`JitPolicy`] bits a program set on this code (`bun:jsc`'s tier controls); zero
    /// from allocation.
    jit_policy: Cell<u8>,
    narrow_positions: Cell<bool>,
    /// Set for bodies built or replaced through Python's code API. Their public
    /// `co_flags` round-trip verbatim, but do not grant compiler-only GC guarantees.
    user_created: Cell<bool>,
    /// The cache arrays, in the cache block `sites` (the other tables' descriptors live in
    /// the load block: [`BlockTables`]).
    attr: Table<AttrCache>,
    global: Table<GlobalCache>,
    call: Table<CallCache>,
    item: Table<ItemCache>,
    iter: Table<IterCache>,
    /// In the load block, but kept here: the closure-variable instructions read it.
    cells: Table<CellDesc>,
    name: ValueCell,
    qualname: ValueCell,
    filename: ValueCell,
    names: ValueCell,
    /// Stand-in fields, or, while `pending` is non-null, its private shared string table.
    stand_in: ValueCell,
    /// `KBASE` of frames running this code: `K[0]` in the load block, past its K block
    /// header ([`Self::block`]); null until the block is built. Machine code loads it and
    /// the entry word after it as a pair ([`Self::CALL_KBASE_OFFSET`]).
    kbase: Cell<*mut Value>,
    /// The execution copy: as many words as `canon`, in the load block.
    words: Cell<*mut Ins>,
    /// The block of the five cache arrays, null until the code first runs ([`materialise`]).
    sites: Cell<*mut Value>,
    /// The JIT's fast-entry slot of the function-entry anchor (null: none).
    jit_entry: Cell<*const EntrySlot>,
    /// The JIT's fast-entry slots of loop and stitch anchors, indexed by
    /// [`Self::jit_slot_index`] (null: no table).
    jit_loops: Cell<*const Cell<*const EntrySlot>>,
    /// The analyses computed the first time they are needed ([`Analyses`]); null until then,
    /// released with the code.
    analyses: Cell<*mut Analyses>,
    /// A strong reference to the blob or the compiled tree; `blob_unit` selects the type.
    pending: Cell<*const ()>,
    /// Element pointer into the backing tree while `pending` is tagged `PENDING_UNIT`
    /// (`*const CodeUnit`) or `LAZY_JS_UNIT` (`*const ts::LazyJsUnit`). On a prepared blob
    /// unit, null or a strong `BlobImage` reference holding the JS source text that
    /// `prepare_blob` left out of `K` ([`Code::kept_source`]).
    pending_data: Cell<*const ()>,
}

/// A fast or receiver arity of code every call must bind with the full binder, and of a
/// function not linked yet ([`unlinked_kbase`]).
pub const NO_FAST_ARITY: u16 = u16::MAX;

/// The header [`unlinked_kbase`] sits behind, read through that pointer alone.
#[repr(transparent)]
struct UnlinkedBlock(#[allow(dead_code)] KBlockHeader);

// SAFETY: never written; read only as the header of a function that is not linked.
unsafe impl Sync for UnlinkedBlock {}

static UNLINKED: UnlinkedBlock = UnlinkedBlock(KBlockHeader {
    entry: null(),
    fast_arity: NO_FAST_ARITY,
    receiver_arity: NO_FAST_ARITY,
    reserved: 0,
    yield_tops: [NO_YIELD_TOP; 2],
    js_bin: null_mut(),
    baseline: null(),
    hot_mask: 0,
    hot_entry: 0,
    hot_armed_mib: 0,
    hot: null_mut(),
    code: Value::NONE,
    attr: null_mut(),
    global: null_mut(),
    call: null_mut(),
    item: null_mut(),
    iter: null_mut(),
});

/// `KBASE` of a function that is not linked: its code is not prepared, or was prepared
/// after the function was made and the function not called since. The header before it
/// has no exact arity and a null entry word, so every exact-arity path declines the
/// function and the binder links it (`function::prepare`). It has no constants.
#[inline(always)]
pub fn unlinked_kbase() -> *const Value {
    (&raw const UNLINKED).wrapping_add(1).cast()
}

/// `blob_unit` tag for an in-memory unit rather than a blob index.
const PENDING_UNIT: u32 = u32::MAX;
/// `blob_unit` tag for a deferred plain-JS inner function (`ts::LazyJsUnit`).
const LAZY_JS_UNIT: u32 = u32::MAX - 1;

struct UnitOwner {
    children: Vec<CodeUnit>,
    lazy: Option<Arc<Vec<ts::LazyJsUnit>>>,
}

struct PendingUnit {
    owner: Arc<UnitOwner>,
    unit: NonNull<CodeUnit>,
}

impl PendingUnit {
    fn unit(&self) -> &CodeUnit {
        // SAFETY: `unit` points into the immutable tree kept alive by `owner`.
        unsafe { self.unit.as_ref() }
    }
}

struct PendingLazyJs {
    _owner: Arc<Vec<ts::LazyJsUnit>>,
    unit: NonNull<ts::LazyJsUnit>,
}

impl PendingLazyJs {
    fn unit(&self) -> &ts::LazyJsUnit {
        // SAFETY: `unit` points into the immutable table kept alive by `_owner`.
        unsafe { self.unit.as_ref() }
    }
}

/// Per-instruction analyses a code object keeps once computed, and its CPython twin.
struct Analyses {
    /// The live-top table when the loaded unit did not supply one.
    tops: OnceCell<Option<Vec<u16>>>,
    /// Largest live prefix observed at a JS coroutine suspension.
    async_image_slots: Cell<usize>,
    /// The allocation plan of this code's resumable objects (`generator::alloc`): `None`
    /// until computed, and again once [`Code::note_async_image_slots`] changes what it
    /// depends on.
    gen_plan: Cell<Option<crate::generator::GenPlan>>,
    /// The collector sets ([`Code::collector_temporaries_at`]), for the collector.
    collector: OnceCell<Option<LiveSets>>,
    /// Fixed-slot collector/snapshot mask for eligible JS functions. Don't reserve a full
    /// LiveSets in the analysis block of every Python code object.
    js_locals: OnceCell<Option<Box<LiveSets>>>,
    /// The live-register sets ([`Code::live_sets`]), for the JIT's recorder, which keeps
    /// them while it records the code ([`Code::shared_live_sets`]).
    live: OnceCell<Option<std::sync::Arc<LiveSets>>>,
    /// The twin [`new_twin`] made of this code (ADR 0181), or `None`; traced with the code.
    twin: ValueCell,
    /// The compiled source of a copy with only `co_names` changed (ADR 0181).
    name_source: ValueCell,
    /// The private K entries supplied by the runtime, not by `co_consts`.
    intrinsics: OnceCell<Box<[(usize, Intrinsic)]>>,
    /// Original location bytes supplied to `CodeType`, when it rebuilt this body.
    wire_linetable: ValueCell,
    /// Internal cell indices in the supplied `co_cellvars` order, if not derived by sorting.
    wire_cellvars: OnceCell<Box<[usize]>>,
    /// The string or AST this code was compiled from, when kept for twins
    /// ([`twin::retain`]); shared by every code object of one compilation.
    source: OnceCell<Arc<twin::Retained>>,
    /// Lazily built mapping from x2 word offsets to CPython byte offsets when this code
    /// object is a twin (ADR 0181).
    twin_offsets: OnceCell<twin::TwinOffsets>,
}

impl Default for Analyses {
    fn default() -> Self {
        Self {
            tops: OnceCell::new(),
            async_image_slots: Cell::new(0),
            gen_plan: Cell::new(None),
            collector: OnceCell::new(),
            js_locals: OnceCell::new(),
            live: OnceCell::new(),
            twin: ValueCell::new(Value::NONE),
            name_source: ValueCell::new(Value::NONE),
            intrinsics: OnceCell::new(),
            wire_linetable: ValueCell::new(Value::NONE),
            wire_cellvars: OnceCell::new(),
            source: OnceCell::new(),
            twin_offsets: OnceCell::new(),
        }
    }
}

const _: () = assert!(
    size_of::<Code>() <= 240,
    "a code object fits its 240-byte size class"
);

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
        if self.is_prepared() {
            tracer.value(self.stand_in.get());
        } else {
            // The shared string cache is not a Python referent.
            tracer.borrowed(self.stand_in.get());
        }
        tracer.values(self.consts());
        // SAFETY: a non-null `analyses` is this code's live box.
        if let Some(analyses) = unsafe { self.analyses.get().as_ref() } {
            tracer.value(analyses.twin.get());
            tracer.value(analyses.name_source.get());
            tracer.value(analyses.wire_linetable.get());
        }
        for site in self.sites_table(&self.attr) {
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
        for plans in self
            .sites_table(&self.attr)
            .iter()
            .map(|site| site.js)
            .chain(self.sites_table(&self.item).iter().map(|site| site.js))
        {
            // SAFETY: non-null pointers are their site's live buffers.
            if let Some(plans) = unsafe { plans.as_ref() } {
                plans.trace(tracer);
            }
        }
        for site in self.sites_table(&self.global) {
            tracer.value(site.name);
        }
        for site in self.sites_table(&self.call) {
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
        self.release_pending();
        self.release_source_blob();
        // SAFETY: released once, here, before the block the counted check reads.
        let sites = unsafe { self.release_sites() };
        let analyses = self.analyses.replace(null_mut());
        if !analyses.is_null() {
            // SAFETY: made by `Box::into_raw` in `analyses` and released once, here.
            drop(unsafe { Box::from_raw(analyses) });
        }
        // SAFETY: the block is released once, here; every table is a view into it.
        let block = unsafe { release_block(&Cell::new(self.block()), &self.block_words) };
        sites + block
    }
}

impl Code {
    /// Frees the cache block and the buffers its sites own; returns the bytes that were
    /// counted for them (a block made only for the canonical words of code that never ran
    /// is not counted, `Code::make_sites_block`). Leaves `sites` dangling: the caller
    /// releases the code or resets the cache tables.
    ///
    /// # Safety
    /// Runs once per cache block, while the load block is live.
    unsafe fn release_sites(&self) -> usize {
        let poly: usize = self
            .sites_table(&self.attr)
            .iter()
            .filter_map(|site| NonNull::new(site.poly))
            // SAFETY: allocated by the attribute slice with one `PolyAttr`, released once here.
            .map(|poly| unsafe { release_buffer(poly, 1) })
            .sum();
        let js: usize = self
            .sites_table(&self.attr)
            .iter()
            .map(|site| site.js)
            .chain(self.sites_table(&self.item).iter().map(|site| site.js))
            .filter_map(NonNull::new)
            // SAFETY: one allocation per active site, released only here.
            .map(|plans| unsafe { release_buffer(plans, 1) })
            .sum();
        let counted = self.is_materialised();
        // SAFETY: the cache block is released once, here (caller contract).
        let sites = unsafe { release_block(&self.sites, &self.sites_words) };
        poly + js + if counted { sites } else { 0 }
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
        is_function_spec(value).then(|| function_spec(value))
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
    /// Byte offset of the frame size (a `u32`), for machine code.
    pub const FRAMESIZE_OFFSET: usize = core::mem::offset_of!(Self, framesize);
    /// Code flags inspected by the JS method-window stub on an exact function.
    pub const FLAGS_OFFSET: usize = core::mem::offset_of!(Self, flags);
    /// Byte offset of the entry word pointer ([`Self::words`]), for the JIT's field table.
    pub const ENTRY_OFFSET: usize = core::mem::offset_of!(Self, words);
    /// Byte offset of the positional parameter count (a `u32`), for the JIT's field table.
    pub const ARGCOUNT_OFFSET: usize = core::mem::offset_of!(Self, argcount);
    /// Byte offset from `KBASE` of the entry word in the K block header, for machine code
    /// that calls a function through its `KBASE`.
    pub const K_ENTRY_OFFSET: isize =
        core::mem::offset_of!(KBlockHeader, entry) as isize - size_of::<KBlockHeader>() as isize;
    /// Byte offset from `KBASE` of the `u16` fast arity ([`NO_FAST_ARITY`]: none).
    pub const K_FAST_ARITY_OFFSET: isize =
        core::mem::offset_of!(KBlockHeader, fast_arity) as isize - size_of::<KBlockHeader>() as isize;
    /// Byte offset from `KBASE` of the `u16` receiver arity ([`NO_FAST_ARITY`]: none).
    pub const K_RECEIVER_ARITY_OFFSET: isize =
        core::mem::offset_of!(KBlockHeader, receiver_arity) as isize - size_of::<KBlockHeader>() as isize;

    /// The first instruction a call runs ([`Self::words`]); null until the code is
    /// prepared, which sends a call through `function::prepare`.
    #[inline(always)]
    pub const fn entry(&self) -> *const Ins {
        self.words.get()
    }

    /// The load block: its K block header, then `K`. Null until built.
    #[inline(always)]
    const fn block(&self) -> *mut Value {
        let kbase = self.kbase.get();
        if kbase.is_null() { kbase } else { kbase.wrapping_sub(KBLOCK_HEADER_WORDS) }
    }

    /// The exact positional signature of a call from Python code or a native, linked or
    /// not: a class member's (`METHOD | JS_THIS`) counts the receiver Python passes first,
    /// a `JS_THIS` function has none.
    pub fn positional_arity(&self) -> u16 {
        if self.has_flags(CodeFlags::JS_THIS) && !self.has_flags(CodeFlags::METHOD) {
            NO_FAST_ARITY
        } else {
            self.exact_arity()
        }
    }

    /// The exact-arity count (F7) of a call that supplies a receiver first: plain
    /// positional parameters only, no generator.
    fn exact_arity(&self) -> u16 {
        const BLOCKING: u32 = CodeFlags::GENERATOR.bits()
            | CodeFlags::COROUTINE.bits()
            | CodeFlags::ASYNC_GENERATOR.bits()
            | CodeFlags::JS_ARGUMENTS.bits()
            | CodeFlags::JS_ARGC.bits()
            | CodeFlags::VARARGS.bits()
            | CodeFlags::VARKEYWORDS.bits();
        let simple = self.flags() & BLOCKING == 0 && self.kwonly() == 0 && self.param_base() == 0;
        match u16::try_from(self.argcount()) {
            Ok(arity) if simple && arity != NO_FAST_ARITY => arity,
            _ => NO_FAST_ARITY,
        }
    }


    /// The `types.CodeType` fields a stand-in ([`new_stand_in`]) or a twin ([`new_twin`])
    /// reports, in constructor order (`co_argcount` … `co_cellvars`, 18 items; a twin's tuple
    /// has its original code object as item [`TWIN_ORIGINAL`]), or `None` for compiled code.
    pub fn stand_in(&self) -> Option<Gc<Tuple>> {
        if self.is_prepared() {
            Gc::<Tuple>::exact(self.stand_in.get())
        } else {
            None
        }
    }

    /// The code object this one is a CPython twin of ([`new_twin`], ADR 0181).
    pub fn twin_original(&self) -> Option<Gc<Self>> {
        let fields = self.stand_in()?;
        (tuple::len(fields) > TWIN_ORIGINAL)
            .then(|| Gc::<Self>::downcast(tuple::item(fields, TWIN_ORIGINAL)))
            .flatten()
    }

    /// The unchanged code to twin from after a name-only `replace` (ADR 0181).
    pub(crate) fn name_source(&self) -> Option<Gc<Self>> {
        // SAFETY: a non-null `analyses` is this code's live box.
        let analyses = unsafe { self.analyses.get().as_ref() }?;
        Gc::<Self>::downcast(analyses.name_source.get())
    }

    /// Keeps the source of a name-only copy. Later replacements share the same source.
    pub(crate) fn set_name_source(code: Gc<Self>, rt: &Rt, source: Gc<Self>) {
        code.analyses().name_source.set(rt, code, source.value(rt));
    }

    /// The input this code object was compiled from, when kept ([`twin::retain`]).
    pub(crate) fn retained(&self) -> Option<Arc<twin::Retained>> {
        // SAFETY: a non-null `analyses` is this code's live box.
        let analyses = unsafe { self.analyses.get().as_ref() }?;
        analyses.source.get().cloned()
    }

    /// Records the input this code object was compiled from; the first record stays.
    pub(crate) fn set_retained(&self, source: &Arc<twin::Retained>) {
        let _ = self.analyses().source.set(Arc::clone(source));
    }

    /// The twin [`new_twin`] made of this code object, if any.
    pub fn cached_twin(&self) -> Option<Gc<Self>> {
        // SAFETY: a non-null `analyses` is this code's live box.
        let analyses = unsafe { self.analyses.get().as_ref() }?;
        Gc::<Self>::downcast(analyses.twin.get())
    }

    /// The lazily computed x2-to-CPython offset map when this code object is a twin.
    fn twin_offsets(&self) -> Option<&twin::TwinOffsets> {
        self.twin_original()?;
        Some(
            self.analyses()
                .twin_offsets
                .get_or_init(|| twin::TwinOffsets::build(self)),
        )
    }

    /// The `f_lasti` / `tb_lasti` / monitoring byte offset for x2 word offset `pc`:
    /// `2 * pc` for ordinary code, or the mapped CPython byte offset for a twin (ADR 0181).
    pub fn lasti(&self, pc: u32) -> u32 {
        match self.twin_offsets() {
            Some(offsets) => offsets.lasti(pc),
            None => pc.saturating_mul(2),
        }
    }

    /// The `PY_START` byte offset: `0` for ordinary code, or CPython's `RESUME 0` for a twin.
    pub fn entry_lasti(&self) -> u32 {
        match self.twin_offsets() {
            Some(offsets) => offsets.entry_lasti(),
            None => 0,
        }
    }

    /// The `f_lasti` of a newly created, unstarted generator/coroutine/async-generator frame:
    /// `0` for ordinary code, or the instruction after `RETURN_GENERATOR` for a twin.
    pub fn created_lasti(&self) -> u32 {
        match self.twin_offsets() {
            Some(offsets) => offsets.created_lasti(),
            None => 0,
        }
    }

    /// The `f_lasti` (and `PY_RESUME` offset) of a generator/coroutine suspended at x2 word
    /// offset `pc`: `2 * pc` for ordinary code, or CPython's post-yield `RESUME` for a twin.
    pub fn suspended_lasti(&self, pc: u32) -> u32 {
        match self.twin_offsets() {
            Some(offsets) => offsets.suspended_lasti(pc),
            None => pc.saturating_mul(2),
        }
    }

    /// CPython's `(source, left, right)` byte-offset branches (`co_branches()`) for a twin.
    pub fn twin_branches(&self) -> Vec<(u32, u32, u32)> {
        self.twin_offsets()
            .map_or_else(Vec::new, |offsets| offsets.branches().to_vec())
    }

    /// Maps an x2 branch at word offset `x2_src` (`x2_is_left` = x2's left branch) for a twin
    /// to CPython's `(cp_is_left, cp_destination_byte_offset)`.
    pub fn twin_branch_event(&self, x2_src: u32, x2_is_left: bool) -> Option<(bool, u32)> {
        self.twin_offsets()?.branch_event(x2_src, x2_is_left)
    }

    /// Whether the load block and constants are ready, independently of the cache arrays.
    #[inline]
    pub const fn is_prepared(&self) -> bool {
        self.pending.get().is_null()
    }

    /// Pins the backing blob over an allocation or reentrant call.
    fn pending_blob(&self) -> Option<Arc<BlobImage>> {
        let ptr = self.pending.get();
        if ptr.is_null() || self.blob_unit.get() >= LAZY_JS_UNIT {
            return None;
        }
        let ptr = ptr.cast::<BlobImage>();
        // SAFETY: `pending` still owns a strong reference; the GIL serializes updates.
        unsafe {
            Arc::increment_strong_count(ptr);
            Some(Arc::from_raw(ptr))
        }
    }

    fn pending_unit(&self) -> Option<&CodeUnit> {
        if self.blob_unit.get() != PENDING_UNIT || self.pending.get().is_null() {
            return None;
        }
        // SAFETY: `pending` pins the immutable tree containing `pending_data`.
        // The borrow must not cross a callback which could prepare this code.
        unsafe { self.pending_data.get().cast::<CodeUnit>().as_ref() }
    }

    /// Pins the compiled tree over an allocation or reentrant call.
    fn pin_pending_unit(&self) -> Option<PendingUnit> {
        let unit = NonNull::from(self.pending_unit()?);
        let ptr = self.pending.get().cast::<UnitOwner>();
        // SAFETY: `pending` still owns one strong reference under the GIL.
        let owner = unsafe {
            Arc::increment_strong_count(ptr);
            Arc::from_raw(ptr)
        };
        Some(PendingUnit { owner, unit })
    }

    fn pending_lazy_js(&self) -> Option<&ts::LazyJsUnit> {
        if self.blob_unit.get() != LAZY_JS_UNIT || self.pending.get().is_null() {
            return None;
        }
        // SAFETY: `pending` pins the immutable `Vec<ts::LazyJsUnit>` containing `pending_data`.
        unsafe { self.pending_data.get().cast::<ts::LazyJsUnit>().as_ref() }
    }

    /// Pins the deferred JS function table over an allocation or reentrant call.
    fn pin_lazy_js(&self) -> Option<PendingLazyJs> {
        let unit = NonNull::from(self.pending_lazy_js()?);
        let ptr = self.pending.get().cast::<Vec<ts::LazyJsUnit>>();
        // SAFETY: `pending` still owns one strong reference under the GIL.
        let owner = unsafe {
            Arc::increment_strong_count(ptr);
            Arc::from_raw(ptr)
        };
        Some(PendingLazyJs {
            _owner: owner,
            unit,
        })
    }

    /// The blob of a prepared blob unit whose JS source text stayed in it.
    fn source_blob(&self) -> Option<&BlobImage> {
        if !self.is_prepared() || self.blob_unit.get() >= LAZY_JS_UNIT {
            return None;
        }
        // SAFETY: on a prepared blob unit `pending_data` is null or owns a strong reference.
        unsafe { self.pending_data.get().cast::<BlobImage>().as_ref() }
    }

    /// Keeps `blob` for [`Self::kept_source`]; the first record stays.
    fn keep_source_blob(&self, blob: &Arc<BlobImage>) {
        if self.is_prepared() && self.blob_unit.get() < LAZY_JS_UNIT && self.pending_data.get().is_null() {
            self.pending_data.set(Arc::into_raw(Arc::clone(blob)).cast());
        }
    }

    fn release_source_blob(&self) {
        if self.blob_unit.get() < LAZY_JS_UNIT {
            let blob = self.pending_data.replace(null());
            if !blob.is_null() {
                // SAFETY: `keep_source_blob` published exactly one strong reference here.
                drop(unsafe { Arc::from_raw(blob.cast::<BlobImage>()) });
            }
        }
    }

    /// The `K` index, blob and string ID of the `Function.prototype.toString` text that
    /// `prepare_blob` left in the blob (`K` holds `undefined` there), if any.
    pub(crate) fn kept_source(&self) -> Option<(usize, Arc<BlobImage>, u32)> {
        let blob = self.source_blob()?;
        let unit = blob.unit(self.blob_unit.get())?;
        let Some(Ok(ConstView::Tuple(mut items))) = unit.constants().last() else {
            return None;
        };
        let at = items.nth(1)?.index();
        if !self.consts().get(at)?.is_undefined() {
            return None;
        }
        let Some(Ok(ConstView::Str(id))) = unit.constants().nth(at) else {
            return None;
        };
        let ptr = core::ptr::from_ref(blob);
        // SAFETY: `pending_data` owns a strong reference to this blob under the GIL.
        let blob = unsafe {
            Arc::increment_strong_count(ptr);
            Arc::from_raw(ptr)
        };
        Some((at, blob, id))
    }

    fn release_pending(&self) {
        let pending = self.pending.replace(null());
        if !pending.is_null() {
            match self.blob_unit.get() {
                PENDING_UNIT => {
                    self.pending_data.set(null());
                    // SAFETY: exactly one strong reference was published in this field.
                    drop(unsafe { Arc::from_raw(pending.cast::<UnitOwner>()) });
                }
                LAZY_JS_UNIT => {
                    self.pending_data.set(null());
                    // SAFETY: exactly one strong reference was published in this field.
                    drop(unsafe { Arc::from_raw(pending.cast::<Vec<ts::LazyJsUnit>>()) });
                }
                _ => {
                    // SAFETY: exactly one strong reference was published in this field.
                    drop(unsafe { Arc::from_raw(pending.cast::<BlobImage>()) });
                }
            }
        }
    }

    /// The canonical instructions of a prepared body of exactly `N` words, for a builtin
    /// that decides from a callback's shape how to drive it before any call
    /// (`js_runtime::callback`, which prepares the code first). `None` for any other length,
    /// and for code not prepared.
    #[inline]
    pub(crate) fn short_body<const N: usize>(&self) -> Option<[Ins; N]> {
        // The length first: `canon` lays out the cache block to place the words.
        if !self.is_prepared() || self.canon_len() != N {
            return None;
        }
        self.canon().try_into().ok()
    }

    /// The number of closure cells from the loaded table or its deferred input.
    pub fn free_count(&self) -> usize {
        let is_free = |cell: CellDesc| cell.source.closure_entry().is_some();
        let pending = self.pending.get();
        if let Some(unit) = self.pending_unit() {
            return unit
                .cells
                .iter()
                .copied()
                .filter(|&cell| is_free(cell))
                .count();
        }
        if let Some(lazy) = self.pending_lazy_js() {
            return lazy.captures.len();
        }
        // SAFETY: a non-null pointer after the unit/lazy cases above points to the owned blob.
        if let Some(blob) = unsafe { pending.cast::<BlobImage>().as_ref() } {
            blob.unit(self.blob_unit.get())
                .expect("indexed code unit")
                .cells()
                .filter(|&cell| is_free(cell))
                .count()
        } else {
            self.cells()
                .iter()
                .copied()
                .filter(|&cell| is_free(cell))
                .count()
        }
    }

    /// The closure entry each free variable reads, from the loaded table or its deferred
    /// input, in descriptor order.
    fn closure_sources(&self) -> Vec<CellSource> {
        let is_free = |cell: &CellDesc| cell.source.closure_entry().is_some();
        let pending = self.pending.get();
        if let Some(unit) = self.pending_unit() {
            return unit.cells.iter().filter(|cell| is_free(cell)).map(|cell| cell.source).collect();
        }
        if let Some(lazy) = self.pending_lazy_js() {
            return lazy
                .captures
                .iter()
                .map(|capture| {
                    if capture.by_value {
                        CellSource::Value(capture.index)
                    } else {
                        CellSource::Closure(capture.index)
                    }
                })
                .collect();
        }
        // SAFETY: a non-null pointer after the unit/lazy cases above points to the owned blob.
        if let Some(blob) = unsafe { pending.cast::<BlobImage>().as_ref() } {
            blob.unit(self.blob_unit.get())
                .expect("indexed code unit")
                .cells()
                .filter(is_free)
                .map(|cell| cell.source)
                .collect()
        } else {
            self.cells().iter().filter(|cell| is_free(cell)).map(|cell| cell.source).collect()
        }
    }

    /// The length a closure tuple needs for this code: one past the largest entry it reads.
    /// That is [`Code::free_count`] unless the code is a JavaScript function reading its
    /// creator's shared environment at that tuple's indices (codegen.md §1.2).
    pub fn closure_len(&self) -> usize {
        self.closure_sources()
            .into_iter()
            .filter_map(CellSource::closure_entry)
            .map(|entry| entry as usize + 1)
            .max()
            .unwrap_or(0)
    }

    /// Whether a function running this code may have a closure of `len` entries (0 for
    /// none): exactly its free variables for Python code, as CPython requires; room for
    /// every entry it reads for JavaScript code, whose closure can be a shared environment
    /// holding its siblings' captures too.
    pub fn closure_len_fits(&self, len: usize) -> bool {
        if self.has_flags(CodeFlags::JS) {
            self.closure_len() <= len
        } else {
            self.free_count() == len
        }
    }

    /// The first entry of `closure` this code reads as a cell that is not one, if any (a
    /// captured value's entry holds anything). `closure` has room for the code
    /// ([`Code::closure_len_fits`]).
    pub fn closure_cell_mismatch(&self, closure: &[Value]) -> Option<usize> {
        self.closure_sources().into_iter().find_map(|source| match source {
            CellSource::Closure(entry) => {
                let entry = entry as usize;
                Gc::<crate::cell::ClosureCell>::downcast(closure[entry]).is_none().then_some(entry)
            }
            _ => None,
        })
    }

    /// Whether `other` can replace this code as a child of the same `MAKE_FUNCTION`: the
    /// same number of free variables for Python code; for JavaScript code no closure entry
    /// read that this code does not read the same way, since the creation site supplies
    /// exactly those.
    pub fn closure_layout_admits(&self, other: Gc<Self>) -> bool {
        if !self.has_flags(CodeFlags::JS) && !other.has_flags(CodeFlags::JS) {
            return self.free_count() == other.free_count();
        }
        let own = self.closure_sources();
        other.closure_sources().iter().all(|source| own.contains(source))
    }

    #[inline(always)]
    const fn canon_len(&self) -> usize {
        self.canon_words.get() as usize
    }

    /// Admission budget for a bytecode loop specialized to this callback. No
    /// deferred body is compiled just to decide which driver should run it.
    pub(crate) fn frame_bound_for_callback(&self) -> bool {
        if self.framesize() > 32 { return false; }
        if self.is_prepared() {
            return self.canon_len() <= 64 && self.loops().is_empty() && self.exceptions().is_empty();
        }
        if let Some(unit) = self.pending_unit() {
            return unit.code.len() <= 64 && unit.loops.is_empty() && unit.exceptions.is_empty();
        }
        if self.pending_lazy_js().is_some() {
            // Source only: do not compile the callback for this decision. If the
            // native traversal invokes it, the next visit can consult real bytecode.
            return false;
        }
        // SAFETY: the remaining pending representation owns a Blob, as in free_count.
        // This lookup cannot allocate or run code while borrowing it.
        let blob = unsafe { self.pending.get().cast::<BlobImage>().as_ref() }.expect("pending blob");
        let unit = blob.unit(self.blob_unit.get()).expect("indexed code unit");
        unit.code().len() <= 64 && unit.loops().len() == 0 && unit.exceptions().len() == 0
    }

    /// Whether the callback has an ordinary call site, whose transitive work a
    /// frame-size or bytecode-length estimate cannot bound. Never compile a lazy
    /// body to make an admission decision.
    pub(crate) fn callback_has_calls(&self) -> bool {
        if self.is_prepared() { return self.call_site_count() != 0; }
        if let Some(unit) = self.pending_unit() { return !unit.sites.call.is_empty(); }
        if self.pending_lazy_js().is_some() { return true; }
        // SAFETY: as in frame_bound_for_callback: a pending serialized unit
        // retains this Blob. Reading its call-site table does not execute code.
        let blob = unsafe { self.pending.get().cast::<BlobImage>().as_ref() }.expect("pending blob");
        blob.unit(self.blob_unit.get()).expect("indexed code unit").call_kwnames().len() != 0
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

    /// The elements of `table`, one of this code's tables in its load block.
    #[inline]
    const fn block_table<'a, T: Copy>(&'a self, table: &'a Table<T>) -> &'a [T] {
        // SAFETY: every table passed here is placed in the load block by `build_block`.
        unsafe { table.as_slice(self.block()) }
    }

    /// The first element of `table`, one of this code's tables in its load block.
    #[inline(always)]
    const fn block_table_ptr<T: Copy>(&self, table: &Table<T>) -> *mut T {
        // SAFETY: as in `block_table`.
        unsafe { table.as_ptr(self.block()) }
    }

    /// The descriptors of the load block's tables, at its end ([`build_block`]); all empty
    /// for code without one (not prepared, or released).
    #[inline(always)]
    const fn block_tables(&self) -> &BlockTables {
        let block = self.block();
        if block.is_null() {
            return &NO_BLOCK_TABLES.0;
        }
        // SAFETY: a load block of `block_words` words ends with its `BlockTables`, which
        // lives as long as the block, which the code (borrowed by `self`) owns.
        unsafe {
            &*block
                .cast::<u8>()
                .add(self.block_words.get() as usize * size_of::<Value>() - size_of::<BlockTables>())
                .cast::<BlockTables>()
        }
    }

    /// The elements of `table`, one of this code's cache arrays (empty until it first ran).
    #[inline]
    const fn sites_table<'a, T: Copy>(&'a self, table: &'a Table<T>) -> &'a [T] {
        // SAFETY: every table passed here is placed in the cache block by `materialise`,
        // which publishes `sites` once they are all placed; before that they are empty.
        unsafe { table.as_slice(self.sites.get()) }
    }

    /// The first element of `table`, one of this code's cache arrays.
    #[inline(always)]
    const fn sites_table_ptr<T: Copy>(&self, table: &Table<T>) -> *mut T {
        // SAFETY: as in `sites_table`.
        unsafe { table.as_ptr(self.sites.get()) }
    }

    /// Whether the live tops take one byte per word (`framesize` fits a byte).
    fn narrow_tops(&self) -> bool {
        u8::try_from(self.framesize()).is_ok()
    }

    /// The live-tops table read as two bytes per word, for code whose `framesize` does not
    /// fit a byte.
    const fn live_tops_wide(&self) -> &Table<u16> {
        self.block_tables().live_tops_wide()
    }

    /// The canonical instruction words (never quickened).
    ///
    /// They end the cache block: [`materialise`] copies them from the execution copy, which
    /// holds them unchanged until the first run but for its entry byte; a reader of code
    /// that never ran makes the cache block here, with only them in it. Code that never runs
    /// so keeps one copy of its instructions.
    #[inline]
    pub fn canon(&self) -> &[Ins] {
        let len = self.canon_len();
        if len == 0 {
            return &[];
        }
        if self.sites.get().is_null() {
            self.make_sites_block();
        }
        let (offset, _) = lazy_canon_layout(self);
        // SAFETY: the cache block holds the `len` copied words at `offset`
        // (`copy_canon`), and lives as long as the code.
        unsafe {
            slice::from_raw_parts(self.sites.get().cast::<u8>().add(offset).cast::<Ins>(), len)
        }
    }

    /// Allocates the cache block of code that has not run yet with the canonical words in it;
    /// [`materialise`] places the cache arrays later and counts the block then.
    #[cold]
    #[inline(never)]
    fn make_sites_block(&self) {
        let (offset, words) = lazy_canon_layout(self);
        let layout = Layout::array::<Value>(words).expect("code cache block size fits");
        // SAFETY: the layout has a nonzero size: it holds the code's nonempty words.
        let Some(block) = NonNull::new(unsafe { alloc::alloc(layout) }) else {
            alloc::handle_alloc_error(layout);
        };
        // SAFETY: the layout gave the copy an aligned range inside the fresh block.
        unsafe { self.copy_canon(block.as_ptr(), offset) };
        self.sites_words.set(words as u32);
        self.sites.set(block.as_ptr().cast());
    }

    /// Writes the canonical words at byte `offset` of `block`: the execution copy, which
    /// nothing has written before the code first runs, with `ENTER` in place of
    /// [`LAZY_ENTRY`] (on Nov 18 an assertion build compared every such copy with one taken
    /// at load over `tools/envscan.py`, `json_min` and the corpus under `--gc-verify`: equal).
    ///
    /// # Safety
    /// `block + offset` is aligned for `Ins` and has room for the code's words; the code
    /// has not run yet.
    unsafe fn copy_canon(&self, block: *mut u8, offset: usize) {
        let words = self.words.get();
        let len = self.canon_len();
        if len == 0 {
            return;
        }
        // SAFETY: caller contract; the execution copy holds `len` words, outside the block.
        unsafe {
            let canon = block.add(offset).cast::<Ins>();
            canon.copy_from_nonoverlapping(words, len);
            if canon.read().op_byte() == LAZY_ENTRY {
                // The verifier requires both unused ENTER operands to be zero.
                canon.write(Ins::ad(Op::ENTER, 0, 0));
            }
        }
    }

    /// Bytes of instruction words this code holds: the execution copy, and the canonical
    /// words once they were copied out of it.
    pub const fn instruction_bytes(&self) -> usize {
        let copies = if self.sites.get().is_null() { 1 } else { 2 };
        copies * self.canon_len() * size_of::<Ins>()
    }

    /// First word of the execution copy: where calls enter (`ENTER`).
    #[inline(always)]
    pub const fn words(&self) -> *mut Ins {
        self.words.get()
    }

    /// The word offset of `pc`, a pointer into the execution copy.
    ///
    /// # Safety
    /// `pc` must point into or one past this code's execution copy.
    #[inline]
    pub const unsafe fn pc_of(&self, pc: *const Ins) -> u32 {
        // SAFETY: the caller guarantees that `pc` belongs to this execution copy.
        let offset = unsafe { pc.offset_from(self.words.get()) };
        debug_assert!(
            offset >= 0 && offset as usize <= self.canon_len(),
            "PC outside its code"
        );
        offset as u32
    }

    /// The execution-copy pointer for word offset `pc`.
    #[inline]
    pub const fn at(&self, pc: u32) -> *const Ins {
        self.words.get().wrapping_add(pc as usize)
    }

    /// The word offset of the execution-copy pointer `pc`, if it is an instruction word of
    /// this code (the inverse of [`Self::at`]).
    pub fn offset_of(&self, pc: *const Ins) -> Option<u32> {
        let first = self.at(0).addr();
        let bytes = pc.addr().checked_sub(first)?;
        let offset = bytes / size_of::<Ins>();
        (bytes.is_multiple_of(size_of::<Ins>()) && offset < self.canon_len())
            .then(|| u32::try_from(offset).ok())
            .flatten()
    }

    /// `KBASE` for frames of this code: `K[0]`.
    #[inline(always)]
    pub const fn kbase(&self) -> *const Value {
        self.kbase.get()
    }

    /// The constants `K`, materialised.
    #[inline]
    pub const fn consts(&self) -> &[Value] {
        let kblock = self.block();
        if kblock.is_null() {
            return &[];
        }
        // SAFETY: a published K block holds the header and `nconsts` initialised values.
        unsafe {
            slice::from_raw_parts(kblock.add(KBLOCK_HEADER_WORDS), self.nconsts.get() as usize)
        }
    }

    /// Bytes of the block allocated at load (K block, instruction copies and tables).
    pub const fn block_bytes(&self) -> usize {
        self.block_words.get() as usize * size_of::<Value>()
    }

    /// Bytes of the cache arrays, zero until the code first runs.
    pub const fn sites_bytes(&self) -> usize {
        self.sites_words.get() as usize * size_of::<Value>()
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
        self.sites_table(&self.attr)
    }

    /// Global sites.
    #[inline]
    pub const fn global_sites(&self) -> &[GlobalCache] {
        self.sites_table(&self.global)
    }

    /// Call sites.
    #[inline]
    pub const fn call_sites(&self) -> &[CallCache] {
        self.sites_table(&self.call)
    }

    /// Item sites.
    #[inline]
    pub const fn item_sites(&self) -> &[ItemCache] {
        self.sites_table(&self.item)
    }

    /// Iterator sites.
    #[inline]
    pub const fn iter_sites(&self) -> &[IterCache] {
        self.sites_table(&self.iter)
    }

    /// True once the code has run: its five cache arrays exist ([`materialise`]). Before,
    /// the site accessors above are empty; the descriptor accessors below always work.
    #[inline]
    pub const fn is_materialised(&self) -> bool {
        // SAFETY: a nonempty execution copy holds word 0.
        !self.sites.get().is_null()
            && (self.canon_len() == 0 || unsafe { self.words.get().read() }.op_byte() != LAZY_ENTRY)
    }

    /// Number of attribute sites.
    #[inline]
    pub const fn attr_site_count(&self) -> usize {
        self.block_tables().attr_names.len()
    }

    /// Number of global sites.
    #[inline]
    pub const fn global_site_count(&self) -> usize {
        self.block_tables().global_names.len()
    }

    /// Number of call sites.
    #[inline]
    pub const fn call_site_count(&self) -> usize {
        self.block_tables().call_kwnames.len()
    }

    /// Number of subscript sites.
    #[inline]
    pub const fn item_site_count(&self) -> usize {
        self.item_count.get() as usize
    }

    /// Number of iterator sites.
    #[inline]
    pub const fn iter_site_count(&self) -> usize {
        self.block_tables().iter_kinds.len()
    }

    /// Names indexed by the attribute and global cache operands, respectively.
    pub fn site_names(&self) -> (&[NameIdx], &[NameIdx]) {
        (
            self.block_table(&self.block_tables().attr_names),
            self.block_table(&self.block_tables().global_names),
        )
    }

    /// Keyword tuple indices of all call sites, `NO_KWNAMES` for positional calls.
    pub(crate) fn call_keywords(&self) -> &[u32] {
        self.block_table(&self.block_tables().call_kwnames)
    }

    /// The private intrinsic entries of this prepared code's constant pool.
    pub(crate) fn intrinsic_constants(&self) -> &[(usize, Intrinsic)] {
        // SAFETY: a non-null `analyses` is this code's live box.
        unsafe { self.analyses.get().as_ref() }
            .and_then(|analyses| analyses.intrinsics.get())
            .map_or(&[], |entries| entries)
    }

    /// Records the private intrinsic entries without allocating for an ordinary pool.
    fn set_intrinsic_constants(&self, entries: Box<[(usize, Intrinsic)]>) {
        if !entries.is_empty() {
            let _ = self.analyses().intrinsics.set(entries);
        }
    }

    /// Exact bytes supplied to `CodeType`, or none for compiled code and changed locations.
    pub(crate) fn wire_linetable(&self) -> Option<Value> {
        // SAFETY: a non-null `analyses` is this code's live box.
        unsafe { self.analyses.get().as_ref() }
            .map(|analyses| analyses.wire_linetable.get())
            .filter(|value| !value.is_none())
    }

    /// The explicitly supplied `co_cellvars` order, if sorting would report a different one.
    pub(crate) fn wire_cellvars(&self) -> Option<&[usize]> {
        // SAFETY: a non-null `analyses` is this code's live box.
        unsafe { self.analyses.get().as_ref() }
            .and_then(|analyses| analyses.wire_cellvars.get())
            .map(Box::as_ref)
    }

    /// The interned name of attribute site `site`.
    pub fn attr_name(&self, site: usize) -> Value {
        self.name_at(self.block_table(&self.block_tables().attr_names)[site])
    }

    /// Whether attribute site `site` is a `JS_SET_PROP` that defines a class field
    /// (`compiler::Sites::fields`) rather than assigning.
    pub fn is_field_site(&self, site: usize) -> bool {
        u32::try_from(site).is_ok_and(|site| self.block_table(&self.block_tables().field_sites).binary_search(&site).is_ok())
    }

    /// The interned name of global site `site`.
    pub fn global_name(&self, site: usize) -> Value {
        self.name_at(self.block_table(&self.block_tables().global_names)[site])
    }

    /// The `KwNames` tuple of call site `site`, or `None` for positional calls.
    pub const fn call_kwnames(&self, site: usize) -> Value {
        match self.block_table(&self.block_tables().call_kwnames)[site] {
            NO_KWNAMES => Value::NONE,
            index => self.consts()[index as usize],
        }
    }

    /// What iterator site `site` iterates for.
    pub const fn iter_site_kind(&self, site: usize) -> IterSite {
        self.block_table(&self.block_tables().iter_kinds)[site]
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

    /// A side-table record at the PC of a verified binary instruction.
    #[inline(always)]
    pub(crate) fn js_bin_site(&self, pc: u32) -> *mut JsBinSite {
        // SAFETY: the caller supplies a PC selected by the same opcode/selector predicate
        // used when the code's K block reserved and populated this table.
        unsafe { js_bin_site(self.kbase(), self.at(pc)) }
    }

    /// The opcode in place in the execution copy at word `pc` (a quickened form, or the
    /// canonical opcode): `ENTER` for the entry of code that has not run yet, whose byte is
    /// [`LAZY_ENTRY`] until then; `None` for an X word or a `WIDE` prefix's operand word.
    pub const fn execution_op(&self, pc: u32) -> Option<Op> {
        if pc as usize >= self.canon_len() {
            return None;
        }
        // SAFETY: the execution copy holds as many words as `canon`.
        let word = unsafe { self.words.get().add(pc as usize).read() };
        if pc == 0 && word.op_byte() == LAZY_ENTRY {
            return Some(Op::ENTER);
        }
        word.op()
    }

    /// The name of every fixed slot `0 .. nlocals` (`.generator`, `.locals` for slot 0).
    #[inline]
    pub const fn slot_names(&self) -> &[NameIdx] {
        self.block_table(&self.block_tables().slot_names)
    }

    /// Tuple locals reconstructed from fixed component slots, in named slot order.
    pub const fn virtual_tuples(&self) -> &[VirtualTuple] {
        self.block_table(&self.block_tables().virtual_tuples)
    }

    /// Lowered membership tests in small displays, ascending by PC (codegen.md §2.2.3).
    pub const fn membership(&self) -> &[MembershipRegion] {
        self.block_table(&self.block_tables().membership)
    }

    /// The virtual tuple for a named fixed slot, if any.
    pub fn virtual_tuple(&self, slot: usize) -> Option<VirtualTuple> {
        let tuples = self.virtual_tuples();
        let index = tuples.binary_search_by_key(&slot, |tuple| tuple.slot as usize).ok()?;
        Some(tuples[index])
    }

    /// Whether a fixed slot is a private component of a virtual tuple.
    pub fn is_virtual_component(&self, slot: usize) -> bool {
        let tuples = self.virtual_tuples();
        let index = tuples.partition_point(|tuple| tuple.first as usize <= slot);
        index > 0 && slot < (tuples[index - 1].first + tuples[index - 1].len) as usize
    }

    /// The interned name of fixed slot `slot` (for `UnboundLocalError` messages).
    pub fn slot_name(&self, slot: usize) -> Value {
        self.name_at(self.slot_names()[slot])
    }

    /// Cell and free-variable descriptors: `Slot` cells first, then `Closure` cells.
    #[inline]
    pub const fn cells(&self) -> &[CellDesc] {
        self.block_table(&self.cells)
    }

    /// The exception table, sorted and disjoint.
    #[inline]
    pub const fn exceptions(&self) -> &[ExceptionEntry] {
        self.block_table(&self.block_tables().exceptions)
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
    /// `[nlocals, framesize]`; `framesize` when the analysis cannot model the code or `pc`
    /// is past its end. A unit may supply a table; otherwise it is computed on first use.
    /// The collector scans exactly these slots of a frame at `pc` and clears the rest.
    pub fn live_top(&self, pc: u32) -> usize {
        if self.block_tables().live_tops_narrow.len.get() == 0 && (pc as usize) < self.canon_len() {
            self.analyses()
                .tops
                .get_or_init(|| compiler::bounded_live_tops(&CodeLive(self)));
        }
        // The table exists now, so the lookup answers.
        self.known_live_top(pc).unwrap_or_else(|| self.framesize())
    }

    /// [`Self::live_top`] without computing anything: `None` while the code has neither a
    /// supplied table nor the computed one. Inline and call-free, for handlers.
    #[inline(always)]
    pub fn known_live_top(&self, pc: u32) -> Option<usize> {
        let framesize = self.framesize();
        let index = pc as usize;
        if index >= self.canon_len() {
            return Some(framesize);
        }
        let top = if self.block_tables().live_tops_narrow.len.get() == 0 {
            let analyses = self.analyses.get();
            if analyses.is_null() {
                return None;
            }
            // SAFETY: a non-null `analyses` is the box `Self::analyses` made, alive until
            // `release`.
            unsafe { &*analyses }
                .tops
                .get()?
                .as_ref()
                .and_then(|tops| tops.get(index))
                .copied()
                .map(usize::from)
        } else if self.narrow_tops() {
            self.block_table(&self.block_tables().live_tops_narrow)
                .get(index)
                .map(|&top| usize::from(top))
        } else {
            self.block_table(self.live_tops_wide())
                .get(index)
                .map(|&top| usize::from(top))
        };
        Some(top.map_or(framesize, |top| {
            top.clamp(self.nlocals().min(framesize), framesize)
        }))
    }

    /// [`Self::live_top`] of the `YIELD` at word `pc`, recorded in the K block's yield
    /// entries ([`cached_yield_top`]) for the next suspension there.
    ///
    /// The newest entry goes first ([`Self::record_yield_top`]), so a body alternating
    /// between two `YIELD`s finds both. The code has a load block (it runs).
    pub fn yield_live_top(&self, pc: u32) -> usize {
        let top = self.live_top(pc);
        self.record_yield_top(pc, top);
        top
    }

    /// Records `top`, the live top of the `YIELD` at word `pc`, as the newest of the K block's
    /// yield entries (the older one keeps the previous newest). Idempotent cache state: a
    /// handler may record before it bails to its generic variant.
    #[inline(always)]
    pub fn record_yield_top(&self, pc: u32, top: usize) {
        let header = self.kblock_header();
        // SAFETY: the K block header lives as long as the code object; it is written only by
        // the thread that runs the code, between instructions.
        unsafe {
            let tops = &raw mut (*header).yield_tops;
            (*tops)[1] = (*tops)[0];
            (*tops)[0] = u64::from(pc) << 32 | top as u64;
        }
    }

    /// The binder's prefix if this JS function has never suspended; otherwise enough
    /// for the largest suspension observed so far. A miss grows the individual image.
    pub(crate) fn async_image_slots(&self) -> usize {
        if self.user_created.get() || !self.is_prepared() {
            return self.framesize();
        }
        self.clear_start().max(self.analyses().async_image_slots.get())
    }

    /// Avoid the same spill on subsequent calls of this function.
    pub(crate) fn note_async_image_slots(&self, live: usize) {
        let analyses = self.analyses();
        analyses.async_image_slots.set(analyses.async_image_slots.get().max(live));
        analyses.gen_plan.set(None);
    }

    /// The cached allocation plan of this code's resumable objects.
    #[inline(always)]
    pub(crate) const fn gen_plan(&self) -> Option<crate::generator::GenPlan> {
        // SAFETY: a non-null `analyses` is this code's live box.
        match unsafe { self.analyses.get().as_ref() } {
            Some(analyses) => analyses.gen_plan.get(),
            None => None,
        }
    }

    /// Caches `plan` when nothing but [`Self::note_async_image_slots`] can still change
    /// what it was computed from: prepared code keeps its frame size, flags and parameter
    /// prefix.
    pub(crate) fn cache_gen_plan(&self, plan: crate::generator::GenPlan) {
        if self.is_prepared() {
            self.analyses().gen_plan.set(Some(plan));
        }
    }

    /// [`Self::live_top`] for a code pointer, or `None` when `pc` is not inside this code's
    /// execution copy (a frame whose published PC belongs to another code).
    pub fn live_top_at(&self, pc: *const Ins) -> Option<usize> {
        let start = self.words.get().addr();
        let offset = pc.addr().checked_sub(start)? / size_of::<Ins>();
        (offset < self.canon_len()).then(|| self.live_top(offset as u32))
    }

    /// The live top for a stack scan, which will also ask for the precise collector row.
    /// When neither map exists, project them both from one solve. Other users of either
    /// map alone still pay only for the one they need.
    pub(crate) fn collector_live_top_at(&self, pc: *const Ins) -> Option<usize> {
        let offset = self.offset_of(pc)?;
        if self.block_tables().live_tops_narrow.len.get() == 0 {
            let analyses = self.analyses();
            if analyses.tops.get().is_none() && analyses.collector.get().is_none() {
                let (sets, tops) = compiler::collector_sets_and_tops(&CodeLive(self));
                let _ = analyses.collector.set(sets);
                let _ = analyses.tops.set(tops);
            }
        }
        Some(self.live_top(offset))
    }

    /// Temporary and (when requested) fixed-local collector masks for one physical frame.
    /// Both tables use the same canonical instruction order, so one PC lookup serves both.
    pub(crate) fn collector_masks_at(
        &self,
        pc: *const Ins,
        at_instruction: bool,
        js_locals: bool,
    ) -> Option<(&[u64], Option<&[u64]>)> {
        let offset = self.offset_of(pc)?;
        let temps = self.collector_sets()?;
        let row = if at_instruction {
            temps.index_of(offset)
        } else {
            temps.row_containing(offset)
        }?;
        let locals = if js_locals {
            self.js_local_sets().map(|sets| sets.temporaries(row))
        } else {
            None
        };
        Some((temps.temporaries(row), locals))
    }

    /// The collector set's temporaries of the instruction starting at code pointer `pc` (bit
    /// `b` of word `w`: register `nlocals + 64 * w + b`; codegen.md §1.3.1, "Collector sets"),
    /// or `None` when `pc` is not an instruction start of this code's execution copy or the
    /// code has no sets. The collector reports exactly these temporaries of a frame executing
    /// the instruction at `pc` and clears the others below the frame's live top.
    pub fn collector_temporaries_at(&self, pc: *const Ins) -> Option<&[u64]> {
        let start = self.words.get().addr();
        let offset = pc.addr().checked_sub(start)? / size_of::<Ins>();
        if offset >= self.canon_len() {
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
        let start = self.words.get().addr();
        let offset = pc.addr().checked_sub(start)? / size_of::<Ins>();
        if offset >= self.canon_len() {
            return None;
        }
        let sets = self.collector_sets()?;
        let row = sets.row_containing(u32::try_from(offset).ok()?)?;
        Some(sets.temporaries(row))
    }

    /// The start of the instruction CONTAINING code pointer `pc` (its `WIDE` prefix for a wide
    /// one): for a frame suspended in a call at `ret - 1`, the call instruction itself. `None`
    /// as for [`Self::collector_temporaries_at`].
    pub fn instruction_containing(&self, pc: *const Ins) -> Option<*const Ins> {
        let start = self.words.get();
        let offset = pc.addr().checked_sub(start.addr())? / size_of::<Ins>();
        if offset >= self.canon_len() {
            return None;
        }
        let sets = self.collector_sets()?;
        let row = sets.row_containing(u32::try_from(offset).ok()?)?;
        Some(start.wrapping_add(sets.pc(row) as usize).cast_const())
    }

    /// The collector sets, computed on first use (the live tops' analysis,
    /// `compiler::collector_sets`).
    fn collector_sets(&self) -> Option<&LiveSets> {
        self.analyses()
            .collector
            .get_or_init(|| compiler::collector_sets(&CodeLive(self)))
            .as_ref()
    }

    /// Only compiler-issued metadata can establish that bytecode makes no dynamic local reads.
    pub(crate) fn has_js_local_liveness(&self) -> bool {
        !self.user_created.get() && self.has_flags(CodeFlags::JS | CodeFlags::JS_LIVE_LOCALS)
    }

    /// Collector-safe mask of fixed slots at each instruction of an eligible JS function.
    /// `None` means keep all fixed slots. Consumers honor the VM's keep-dead-locals option
    /// before asking for the mask; the cached analysis itself does not depend on that option.
    pub fn js_local_sets(&self) -> Option<&LiveSets> {
        if !self.has_js_local_liveness() {
            return None;
        }
        self.analyses()
            .js_locals
            .get_or_init(|| compiler::js_local_sets(&CodeLive(self), self.cells()).map(Box::new))
            .as_deref()
    }

    /// The per-instruction live-register sets (`compiler::live_sets`), computed on first use
    /// and kept with the code; `None` when the analysis refuses the code (or it is too large
    /// for one, `compiler::MAX_SET_WORDS`).
    pub fn live_sets(&self) -> Option<&LiveSets> {
        self.live_sets_cell().as_deref()
    }

    /// [`Self::live_sets`], shared: a recording keeps them without copying them.
    pub fn shared_live_sets(&self) -> Option<std::sync::Arc<LiveSets>> {
        self.live_sets_cell().clone()
    }

    fn live_sets_cell(&self) -> &Option<std::sync::Arc<LiveSets>> {
        let analyses = self.analyses();
        analyses.live.get_or_init(|| {
            // The recorder's snapshots read the tops too: project both from one solve.
            if self.block_tables().live_tops_narrow.len.get() == 0 && analyses.tops.get().is_none() {
                let (sets, tops) = compiler::live_sets_and_tops(&CodeLive(self));
                let _ = analyses.tops.set(tops);
                return sets.map(std::sync::Arc::new);
            }
            compiler::live_sets(&CodeLive(self)).map(std::sync::Arc::new)
        })
    }

    /// What wrote each temporary on every path to each instruction (`compiler::origins`),
    /// computed per call: only a trace function's `f_lineno` jump asks.
    pub fn origins(&self) -> Option<compiler::Origins> {
        compiler::origins(&CodeLive(self))
    }

    /// The analyses kept with the code, allocated empty on first use.
    fn analyses(&self) -> &Analyses {
        let mut analyses = self.analyses.get();
        if analyses.is_null() {
            analyses = Box::into_raw(Box::default());
            self.analyses.set(analyses);
        }
        // SAFETY: set once above from a box that lives until `release`.
        unsafe { &*analyses }
    }

    const fn narrow_position_table(&self) -> &Table<NarrowPosition> {
        self.block_tables().narrow_position_table()
    }

    fn narrow_position_runs(&self) -> &[NarrowPosition] {
        if self.narrow_positions.get() {
            self.block_table(self.narrow_position_table())
        } else {
            &[]
        }
    }

    fn wide_position_runs(&self) -> &[PositionEntry] {
        if self.narrow_positions.get() {
            &[]
        } else {
            self.block_table(&self.block_tables().positions)
        }
    }

    /// The position table runs (decoded when stored narrow).
    pub fn positions(&self) -> Cow<'_, [PositionEntry]> {
        let narrow = self.narrow_position_runs();
        if narrow.is_empty() {
            return Cow::Borrowed(self.wide_position_runs());
        }
        let first_line = self.first_line();
        Cow::Owned(narrow.iter().map(|run| run.entry(first_line)).collect())
    }

    /// Bytes the position table occupies in the load block.
    pub const fn position_bytes(&self) -> usize {
        let entry_size = if self.narrow_positions.get() {
            size_of::<NarrowPosition>()
        } else {
            size_of::<PositionEntry>()
        };
        self.block_tables().positions.len() * entry_size
    }

    /// The positions introspection shows (`co_positions()`, `co_lines()`, `dis`), one per code word.
    pub fn shown_locations(&self) -> Vec<Location> {
        let mut shown = Vec::with_capacity(self.canon_len());
        for (words, location) in self.shown_instructions() {
            shown.resize(shown.len() + words, location);
        }
        shown
    }

    /// Each instruction's word count and source position, inheriting the previous position for
    /// a positionless `JMP` that CPython's layout does not have (ADR 0027).
    pub(crate) fn shown_instructions(&self) -> impl Iterator<Item = (usize, Location)> + '_ {
        let len = self.canon_len();
        let inherit = self.wire_linetable().is_none();
        let canonical = (!self.sites.get().is_null()).then(|| self.canon());
        // Until the canonical copy exists, execution still holds canonical opcodes (except
        // LAZY_ENTRY, which execution_op reads as ENTER). Don't allocate that copy just to inspect.
        let op_at = move |pc: u32| {
            canonical.map_or_else(
                || self.execution_op(pc),
                |words| words.get(pc as usize).and_then(|word| word.op()),
            )
        };
        let first_line = self.first_line();
        let mut positions = self
            .narrow_position_runs()
            .iter()
            .map(move |entry| entry.entry(first_line))
            .chain(self.wide_position_runs().iter().copied())
            .peekable();
        let mut pc = 0;
        let mut own = Location::NONE;
        let mut previous = Location::NONE;
        core::iter::from_fn(move || {
            if pc >= len {
                return None;
            }
            while let Some(entry) = positions.next_if(|entry| entry.pc as usize <= pc) {
                own = entry.location;
            }
            let first = op_at(pc as u32);
            let prefix = match first {
                Some(Op::WIDE) => 1,
                Some(Op::WIDE32) => 2,
                _ => 0,
            };
            let core = if prefix != 0 { op_at(pc as u32 + prefix as u32) } else { first };
            let words = core.map_or(1, |op| op.words() + prefix);
            let words = words.min(len - pc);
            let location = if inherit && own == Location::NONE && core == Some(Op::JMP) {
                previous
            } else {
                own
            };
            previous = location;
            pc += words;
            Some((words, location))
        })
    }

    /// CPython-format entries covering the shown positions, with at most eight code words each.
    fn linetable_entries(&self) -> impl Iterator<Item = LineTableEntry> + '_ {
        let mut instructions = self.shown_instructions().peekable();
        let mut line = self.first_line();
        let mut pending = 0;
        let mut location = Location::NONE;
        core::iter::from_fn(move || {
            if pending == 0 {
                (pending, location) = instructions.next()?;
            }
            while pending < 8 {
                let Some((words, _)) = instructions.next_if(|&(_, next)| next == location) else {
                    break;
                };
                pending += words;
            }
            let words = pending.min(8);
            pending -= words;
            Some(LineTableEntry::new(words as u8, location, &mut line))
        })
    }

    /// The encoded location table for compiled code (ADR 0011).
    pub(crate) fn linetable(&self) -> Vec<u8> {
        let mut table = Vec::new();
        for entry in self.linetable_entries() {
            table.extend_from_slice(entry.as_bytes());
        }
        table
    }

    /// Whether `table` is precisely this compiled code's location table.
    pub(crate) fn matches_linetable(&self, mut table: &[u8]) -> bool {
        for entry in self.linetable_entries() {
            let Some(tail) = table.strip_prefix(entry.as_bytes()) else {
                return false;
            };
            table = tail;
        }
        table.is_empty()
    }

    /// A cheap bound, or the actual answer for a stand-in, before counting encoded entries.
    pub(crate) fn linetable_may_exceed(&self, limit: usize) -> bool {
        if let Some(fields) = self.stand_in() {
            return bytes::len(tuple::item(fields, 14)).is_some_and(|len| len > limit);
        }
        let words = self.canon_len();
        // Every raw position run contributes at most one shown run; a positionless run
        // can delay its start through leading jumps, but that cannot add a transition.
        // Each shown run then adds at most one partial eight-word entry.
        let runs = 1 + self.block_tables().positions.len();
        let entries = words.min(words / 8 + runs);
        entries > limit / LineTableEntry::MAX_SIZE
    }

    /// Whether the visible location table exceeds a remote inspection's metadata budget.
    pub(crate) fn linetable_exceeds(&self, limit: usize) -> bool {
        if self.stand_in().is_some() {
            return self.linetable_may_exceed(limit);
        }
        self.linetable_entries()
            .try_fold(limit, |remaining, entry| remaining.checked_sub(entry.len))
            .is_none()
    }

    /// The source range of the instruction at word offset `pc` ([`Location::NONE`] if none).
    pub fn location(&self, pc: u32) -> Location {
        let narrow = self.narrow_position_runs();
        if !narrow.is_empty() {
            let after = narrow.partition_point(|run| u32::from(run.pc) <= pc);
            return after.checked_sub(1).map_or(Location::NONE, |index| {
                narrow[index].entry(self.first_line()).location
            });
        }
        let table = self.wide_position_runs();
        let after = table.partition_point(|entry| entry.pc <= pc);
        after
            .checked_sub(1)
            .map_or(Location::NONE, |index| table[index].location)
    }

    /// Loop-header PCs, ascending.
    #[inline]
    pub const fn loops(&self) -> &[u32] {
        self.block_table(&self.block_tables().loops)
    }

    /// Returns the static [`compiler::BranchHint`] recorded for the branch at word offset `pc`.
    pub fn branch_hint_at(&self, pc: u32) -> compiler::BranchHint {
        let flags = CodeFlags::from_bits_retain(self.flags.get());
        if !flags.contains(CodeFlags::BRANCH_HINTS) {
            return compiler::BranchHint::Neutral;
        }
        let offset = 1 + usize::from(flags.contains(CodeFlags::JS_FUNCTION_METADATA));
        let consts = self.consts();
        let Some(&entry) = consts.len().checked_sub(offset).and_then(|i| consts.get(i)) else {
            return compiler::BranchHint::Neutral;
        };
        let Some(bytes) = Gc::<objects::bytes::Bytes>::downcast(entry) else {
            return compiler::BranchHint::Neutral;
        };
        compiler::lookup_branch_hint(objects::bytes::as_bytes(&bytes), pc)
    }

    /// The hot counters' loop slots ([`Self::loop_counter`]).
    #[inline]
    pub const fn hot(&self) -> *mut u16 {
        self.block_table_ptr(&self.block_tables().hot)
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

    /// Address of the live entry-slot pointer, while this code object is rooted.
    pub fn jit_entry_address(&self) -> *const *const EntrySlot {
        self.jit_entry.as_ptr()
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
        self.jit_loops_mask
            .set(u32::try_from(len.saturating_sub(1)).unwrap_or(u32::MAX));
    }

    /// The length of a fast-entry slot table ([`Self::set_jit_loops`]) in which every
    /// instruction of the code has a cell of its own: a power of two at least the word count.
    pub const fn jit_slots_len(&self) -> usize {
        self.canon_len().next_power_of_two()
    }

    /// The cell of the fast-entry slot table that the execution-copy address `pc` selects.
    ///
    /// Distinct for every instruction of the code when the table has
    /// [`Self::jit_slots_len`] cells (the words are consecutive).
    #[inline(always)]
    pub fn jit_slot_index(&self, pc: *const Ins) -> usize {
        (pc.addr() >> 2) & self.jit_loops_mask.get() as usize
    }

    /// The number of loop hot-counter slots.
    pub const fn hot_slots(&self) -> usize {
        self.block_tables().hot.len()
    }

    /// The loop hot-counter slot the execution-copy address `pc` selects.
    #[inline(always)]
    pub fn hot_slot(&self, pc: *const Ins) -> usize {
        (pc.addr() >> 2) & (self.block_tables().hot.len() - 1)
    }

    /// The hot counter of the loop header at word offset `header` ([`crate::hot`]): the loop
    /// slot its execution-copy address selects.
    #[inline]
    pub fn loop_counter(&self, header: u32) -> *mut u16 {
        let mask = self.block_tables().hot.len() - 1;
        let slot = (self.at(header).addr() >> 2) & mask;
        self.block_table_ptr(&self.block_tables().hot).wrapping_add(slot)
    }

    /// The tier controls a program set on this code ([`JitPolicy`]).
    #[inline]
    pub fn jit_policy(&self) -> JitPolicy {
        JitPolicy(self.jit_policy.get())
    }

    /// Makes the next `ENTER` of this code trip its entry counter, so the JIT (or the
    /// baseline tier) considers it at its next call (`bun:jsc`'s `optimizeNextInvocation`).
    /// Code whose block is not built yet trips on its own schedule.
    pub fn trip_next_entry(&self) {
        if !self.block().is_null() {
            // SAFETY: a built block starts with its K block header, which lives as long as
            // the code object.
            unsafe { *self.entry_counter() = 1 };
        }
    }

    /// Adds `policy` to the tier controls of this code.
    pub fn add_jit_policy(&self, policy: JitPolicy) {
        self.jit_policy.set(self.jit_policy.get() | policy.0);
    }

    /// Clears `policy` from the tier controls of this code (`_jit.on`).
    pub fn remove_jit_policy(&self, policy: JitPolicy) {
        self.jit_policy.set(self.jit_policy.get() & !policy.0);
    }

    /// The MiB the heap had allocated (`gc::HeapStats::bytes_allocated >> 20`), modulo 2^16,
    /// when this code's hot counters were armed with their thresholds (its block was built).
    /// The JIT paces recordings by it: a first count that took too long does not record.
    pub fn counters_armed_mib(&self) -> u16 {
        // SAFETY: a published K block starts with its header, which lives as long as the code.
        unsafe { (*self.kblock_header()).hot_armed_mib }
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
            code.kbase.get().add(index)
                .write(value);
        };
    }

    /// The K block header.
    const fn kblock_header(&self) -> *mut KBlockHeader {
        self.block().cast()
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
    if string::eq(original, new) {
        return Ok(());
    }
    rooted(rt, 3, |rt, roots| {
        roots.set(0, code.value(rt));
        roots.set(1, original.value(rt));
        roots.set(2, filename);
        rename_code(rt, code, original, filename)
    })
}

/// Gives `code` and its code constants named `original` the filename `filename`.
fn rename_code(rt: &mut Rt, code: Gc<Code>, original: Gc<Str>, filename: Value) -> PyResult<()> {
    if Gc::<Str>::downcast(code.filename()).is_some_and(|current| string::eq(current, original)) {
        prepare_rt(rt, code)?;
        code.filename.set(rt, code, filename);
        for &constant in code.consts() {
            if let Some(child) = Gc::<Code>::downcast(constant) {
                rename_code(rt, child, original, filename)?;
            }
        }
    }
    Ok(())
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

/// The recorded live top of the `YIELD` at word `pc` of the code whose K block holds `kbase`.
///
/// [`Code::live_top`] when one of the two yield entries ([`KBlockHeader::yield_tops`]) holds
/// it; `None` sends the caller to [`Code::yield_live_top`].
///
/// # Safety
/// As [`kblock_header`].
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "an entry's low half is the live top"
)]
pub unsafe fn cached_yield_top(kbase: *const Value, pc: u32) -> Option<usize> {
    // SAFETY: caller contract.
    let [newest, older] = unsafe { kblock_header(kbase) }.yield_tops;
    let key = u64::from(pc);
    if newest >> 32 == key {
        Some(newest as u32 as usize)
    } else if older >> 32 == key {
        Some(older as u32 as usize)
    } else {
        None
    }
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

/// Binary site of the verified (possibly `WIDE`-prefixed) instruction at `at`.
///
/// # Safety
/// `kbase` belongs to the code whose specialisable JS_BINOP starts at `at`.
#[inline(always)]
pub(crate) unsafe fn js_bin_site(kbase: *const Value, at: *const Ins) -> *mut JsBinSite {
    // SAFETY: caller contract. The biased pointer retains the load block's provenance. The
    // wrapping add undoes the allocation-time subtraction and indexes by instruction PC.
    unsafe { kblock_header(kbase).js_bin }.wrapping_add(at.addr() / size_of::<Ins>())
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
    // The pointers from `kbase` on own memory outside the heap, which heap images carry in
    // the code table (`image`).
    rt.admit_image_kind(ObjKind::Code, image::OWNED);
    rt.set_builtin_layout(
        BuiltinType::Code,
        InstanceLayout {
            basic_size: size_of::<Code>() as u32,
            ..InstanceLayout::family(ObjKind::Code)
        },
    );
}

/// Loads a compiler unit without encoding it as a cache file.
pub fn load(vm: &mut VmThread, unit: &CodeUnit) -> PyResult<Gc<Code>> {
    let owner = (!unit.children.is_empty()).then(|| {
        Arc::new(UnitOwner {
            children: unit.children.clone(),
            lazy: None,
        })
    });
    load_unit(vm, unit, owner.as_ref())
}

/// Loads a freshly compiled tree, retaining unprepared descendants without copying it.
pub fn load_owned(vm: &mut VmThread, mut unit: CodeUnit) -> PyResult<Gc<Code>> {
    let owner = (!unit.children.is_empty()).then(|| {
        Arc::new(UnitOwner {
            children: core::mem::take(&mut unit.children),
            lazy: None,
        })
    });
    load_unit(vm, &unit, owner.as_ref())
}

/// Loads a freshly compiled JS module whose eligible inner functions are deferred until first call.
pub fn load_lazy_js(vm: &mut VmThread, mut module: ts::LazyModule) -> PyResult<Gc<Code>> {
    let lazy = (!module.lazy_units.is_empty()).then(|| Arc::new(module.lazy_units));
    let owner = (!module.unit.children.is_empty()).then(|| {
        Arc::new(UnitOwner {
            children: core::mem::take(&mut module.unit.children),
            lazy,
        })
    });
    load_unit(vm, &module.unit, owner.as_ref())
}

fn load_unit(
    vm: &mut VmThread,
    unit: &CodeUnit,
    owner: Option<&Arc<UnitOwner>>,
) -> PyResult<Gc<Code>> {
    rooted(vm, 1, |vm, roots| {
        let code = new_unit_shell(&mut vm.rt, unit, Value::UNBOUND)?;
        roots.set(0, code.value(&vm.rt));
        let children = owner.map_or(&[][..], |owner| owner.children.as_slice());
        prepare_unit(vm, code, unit, children, owner)?;
        Ok(code)
    })
}

fn new_lazy_js_shell(
    rt: &mut Rt,
    lazy: &ts::LazyJsUnit,
    filename: Value,
) -> PyResult<Gc<Code>> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, unit_string(rt, &lazy.name, true)?);
        roots.set(
            1,
            if &*lazy.qualname == &*lazy.name {
                roots[0]
            } else {
                unit_string(rt, &lazy.qualname, false)?
            },
        );
        roots.set(
            2,
            if filename.is_unbound() {
                unit_string(rt, &lazy.filename, false)?
            } else {
                filename
            },
        );
        let code = rt.alloc::<Code>(rt.ty(BuiltinType::Code), size_of::<Code>())?;
        let param_base = lazy.flags.param_base();
        code.argcount.set(lazy.argcount);
        code.posonly.set(0);
        code.kwonly.set(0);
        code.nlocals.set(0);
        code.framesize.set(0);
        code.param_base.set(param_base as u8);
        code.locals_slot.set(NO_LOCALS_SLOT);
        code.param_count.set(lazy.flags.param_count(lazy.argcount, 0));
        code.first_line.set(lazy.first_line);
        code.flags.set(lazy.flags.bits());
        code.docstring.set(NO_DOCSTRING);
        code.name.set(rt, code, roots[0]);
        code.qualname.set(rt, code, roots[1]);
        code.filename.set(rt, code, roots[2]);
        Ok(code)
    })
}

fn new_unit_shell(rt: &mut Rt, unit: &CodeUnit, filename: Value) -> PyResult<Gc<Code>> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, unit_string(rt, &unit.name, true)?);
        roots.set(1, if unit.qualname == unit.name {
            roots[0]
        } else {
            unit_string(rt, &unit.qualname, false)?
        });
        roots.set(2, if filename.is_unbound() {
            unit_string(rt, &unit.filename, false)?
        } else {
            filename
        });
        let code = rt.alloc::<Code>(rt.ty(BuiltinType::Code), size_of::<Code>())?;
        let param_base = unit.param_base();
        code.argcount.set(unit.argcount);
        code.posonly.set(parameter_count(unit.posonly));
        code.kwonly.set(parameter_count(unit.kwonly));
        code.nlocals.set(unit.nlocals);
        code.framesize.set(unit.framesize);
        code.param_base.set(param_base as u8);
        code.locals_slot.set(if unit.flags.contains(CodeFlags::OPTIMIZED) {
            NO_LOCALS_SLOT
        } else {
            (param_base - 1) as u8
        });
        code.param_count.set(unit.param_count());
        code.first_line.set(unit.first_line);
        code.flags.set(unit.flags.bits());
        code.docstring.set(unit.docstring.map_or(NO_DOCSTRING, ConstIdx::raw));
        code.name.set(rt, code, roots[0]);
        code.qualname.set(rt, code, roots[1]);
        code.filename.set(rt, code, roots[2]);
        Ok(code)
    })
}

fn prepare_unit(
    vm: &mut VmThread,
    code: Gc<Code>,
    unit: &CodeUnit,
    children: &[CodeUnit],
    owner: Option<&Arc<UnitOwner>>,
) -> PyResult<()> {
    let was_pending = !code.is_prepared();
    abi::try_rooted(vm, 2 + unit.consts.len(), |vm, roots| {
        let rt = &mut vm.rt;
        roots.set(0, code.value(rt));
        let names = tuple::new_uninitialized(rt, unit.names.len())?;
        roots.set(1, names.value(rt));
        for (index, name) in unit.names.iter().enumerate() {
            let name = unit_string(rt, name, true)?;
            // SAFETY: the names tuple is private until it is published below.
            unsafe { tuple::set_initial_item(rt, names, index, name) };
        }
        let source = code.retained();
        let mut intrinsics = Vec::new();
        for (index, constant) in unit.consts.iter().enumerate() {
            if let Constant::Intrinsic(intrinsic) = constant {
                intrinsics.push((index, *intrinsic));
            }
            let value = if index as u32 == code.docstring_index() && code.stand_in.get().is_str() {
                code.stand_in.get()
            } else if let Constant::Code(child) = constant {
                let child = children.get(*child as usize).ok_or_else(|| {
                    vm.rt.raise(Exc::SystemError, "code constant without its unit")
                })?;
                let owner = owner.expect("a unit with children has an owner");
                let shell = if child.code.is_empty() {
                    let lazy_owner = owner.lazy.as_ref().ok_or_else(|| {
                        vm.rt
                            .raise(Exc::SystemError, "lazy js code constant without its table")
                    })?;
                    let lazy_unit = lazy_owner.get(child.framesize as usize).ok_or_else(|| {
                        vm.rt
                            .raise(Exc::SystemError, "lazy js code index out of range")
                    })?;
                    let filename = if &*unit.filename == &*lazy_unit.filename {
                        code.filename()
                    } else {
                        Value::UNBOUND
                    };
                    let shell = new_lazy_js_shell(&mut vm.rt, lazy_unit, filename)?;
                    shell.blob_unit.set(LAZY_JS_UNIT);
                    shell
                        .pending_data
                        .set(core::ptr::from_ref(lazy_unit).cast());
                    shell
                        .pending
                        .set(Arc::into_raw(Arc::clone(lazy_owner)).cast());
                    shell
                } else {
                    let filename = if unit.filename == child.filename {
                        code.filename()
                    } else {
                        Value::UNBOUND
                    };
                    let shell = new_unit_shell(&mut vm.rt, child, filename)?;
                    shell.blob_unit.set(PENDING_UNIT);
                    shell.pending_data.set(core::ptr::from_ref(child).cast());
                    shell.pending.set(Arc::into_raw(Arc::clone(owner)).cast());
                    shell
                };
                if let Some(source) = &source {
                    shell.set_retained(source);
                }
                shell.value(&vm.rt)
            } else {
                unit_constant(vm, code.filename(), names, &roots[2..index + 2], constant)?
            };
            roots.set(index + 2, value);
        }
        if was_pending && code.is_prepared() {
            return Ok(());
        }

        code.nlocals.set(unit.nlocals);
        code.framesize.set(unit.framesize);
        let counters = Counters::of(vm);
        code.cold_counter
            .set(SiteState::cold(vm.config().quicken).counter);
        let tops = Part::Slice(&unit.live_tops);
        let parts = BlockParts {
            consts: &roots[2..],
            canon: Part::Slice(&unit.code),
            slot_names: Part::Slice(&unit.slot_names),
            virtual_tuples: Part::Slice(&unit.virtual_tuples),
            membership: Part::Slice(&unit.membership),
            cells: Part::Slice(&unit.cells),
            exceptions: Part::Slice(&unit.exceptions),
            tops: if u8::try_from(unit.framesize).is_ok() {
                Tops::Narrowing(tops)
            } else {
                Tops::Wide(tops)
            },
            positions: BlockPositions::Wide(Part::Slice(&unit.positions)),
            loops: Part::Slice(&unit.loops),
            attr_names: Part::Slice(&unit.sites.attr),
            field_sites: Part::Slice(&unit.sites.fields),
            global_names: Part::Slice(&unit.sites.global),
            call_kwnames: CallNames::Sites(&unit.sites.call),
            iter_kinds: Part::Slice(&unit.sites.iter),
            item_count: unit.sites.item,
            steps: compiler::step_sites(&unit.code),
        };
        build_block(&mut vm.rt, code, &parts, counters)?;
        code.names.set(&vm.rt, code, roots[1]);
        code.set_intrinsic_constants(intrinsics.into_boxed_slice());
        code.stand_in.set_immediate(Value::UNBOUND);
        code.release_pending();
        Ok(())
    })
    .map_err(|_| vm.rt.raise(Exc::MemoryError, ErrArg::Empty))?
}

fn unit_string(rt: &mut Rt, text: &str, name: bool) -> PyResult<Value> {
    if name || compiler::cache::interned_literal(text.as_bytes()) {
        intern::intern_str(rt, text)
    } else {
        string::from_str(rt, text)
    }
}

fn unit_literal_string(rt: &mut Rt, text: &frontend::ast::PyStr) -> PyResult<Value> {
    match std::str::from_utf8(text.as_bytes()) {
        Ok(text) => unit_string(rt, text, false),
        Err(_) => {
            let points: Vec<u32> = text.code_points().collect();
            string::from_code_points(rt, &points)
        }
    }
}

fn unit_constant(
    vm: &mut VmThread,
    filename: Value,
    names: Gc<Tuple>,
    consts: &[Value],
    constant: &Constant,
) -> PyResult<Value> {
    let rt = &mut vm.rt;
    match constant {
        Constant::None => Ok(Value::NONE),
        Constant::Ellipsis => Ok(Value::ELLIPSIS),
        Constant::Undefined => Ok(Value::UNDEFINED),
        Constant::Filename => Ok(filename),
        Constant::Bool(value) => Ok(Value::from_bool(*value)),
        Constant::Int(n) | Constant::BigInt(n) => {
            let output = integer_output(vm, matches!(constant, Constant::BigInt(_)))?;
            match n {
                Int::Small(word) => output.word(&mut vm.rt, i128::from(*word)),
                Int::Big { negative, magnitude } => output.from_digits(&mut vm.rt, *negative, magnitude.iter().copied()),
            }
        }
        Constant::Float(bits) => Ok(Value::from_f64(f64::from_bits(*bits))),
        Constant::Complex { real, imag } => {
            complex::new(rt, f64::from_bits(*real), f64::from_bits(*imag))
        }
        Constant::Str(text) => unit_literal_string(rt, &text.as_py_str()),
        Constant::Bytes(data) => bytes::from_bytes(rt, data),
        Constant::Tuple(items) | Constant::Template(items) => {
            const_tuple(rt, consts, items.iter().copied())
        }
        Constant::FrozenSet(items) => {
            let items = const_tuple(rt, consts, items.iter().copied())?;
            let frozenset = rt.ty(BuiltinType::FrozenSet).value(rt);
            call::call(rt, frozenset, &[items], Value::NONE)
        }
        Constant::Slice { start, stop, step } => {
            slice_object::new(rt, consts[start.index()], consts[stop.index()], consts[step.index()])
        }
        Constant::Code(_) => unreachable!("code constants are loaded as shells"),
        Constant::Function(spec) => function_spec_value(rt, spec),
        Constant::KwNames(items) => name_tuple(rt, names, items.iter().copied()),
        Constant::DictShape(items) => dict::literal_descriptor(
            rt, items.iter().map(|item| (item.raw(), consts[item.index()])),
        ),
        Constant::ClassPattern(pattern) => class_pattern_value(
            rt, names, pattern.positional, pattern.keywords.iter().copied(),
        ),
        Constant::Intrinsic(intrinsic) => intrinsic_value(vm, *intrinsic),
    }
}

/// Loads the root unit and defers the tables of its child code objects.
pub fn load_blob(vm: &mut VmThread, blob: Blob) -> PyResult<Gc<Code>> {
    load_named_blob(vm, BlobImage::private(blob), None)
}

/// Loads a blob, binding the filename of a relocatable JS module to its actual path.
pub(crate) fn load_named_blob(vm: &mut VmThread, blob: Arc<BlobImage>, filename: Option<&str>) -> PyResult<Gc<Code>> {
    rooted(vm, 2, |vm, slots| {
        let strings = tuple::new_private_table(&mut vm.rt, blob.string_count())?;
        slots.set(0, strings.value(&vm.rt));
        let filename = match filename {
            Some(name) => string::from_str(&mut vm.rt, name)?,
            None => Value::UNBOUND,
        };
        let unit = blob.root();
        let code = new_pending(vm, &blob, &unit, strings, filename)?;
        slots.set(1, code.value(&vm.rt));
        prepare_blob(vm, code, &blob, &unit, strings)?;
        Ok(code)
    })
}

/// Makes a shell with frame shape and independently readable name, qualname and filename.
fn new_pending(
    vm: &mut VmThread,
    blob: &Arc<BlobImage>,
    unit: &UnitView<'_>,
    strings: Gc<Tuple>,
    filename: Value,
) -> PyResult<Gc<Code>> {
    rooted(vm, 3, |vm, roots| {
        roots.set(2, filename);
        for (index, id) in [unit.name(), unit.qualname()].into_iter().enumerate() {
            roots.set(index, blob_string(&mut vm.rt, blob, strings, id)?);
        }
        if filename == Value::UNBOUND {
            roots.set(2, blob_string(&mut vm.rt, blob, strings, unit.filename())?);
        }
        let rt = &mut vm.rt;
        let ty = rt.ty(BuiltinType::Code);
        let code = rt.alloc::<Code>(ty, size_of::<Code>())?;
        set_scalars(code, unit);
        code.name.set(rt, code, roots[0]);
        code.qualname.set(rt, code, roots[1]);
        code.filename.set(rt, code, roots[2]);
        code.blob_unit.set(unit.index());
        code.stand_in.set(rt, code, strings.value(rt));
        code.pending.set(Arc::into_raw(Arc::clone(blob)).cast());
        Ok(code)
    })
}

/// Interns each marked string once per blob and shares every string across its units.
fn blob_string(rt: &mut Rt, blob: &Blob, strings: Gc<Tuple>, id: u32) -> PyResult<Value> {
    let index = id as usize;
    let existing = tuple::item(strings, index);
    if existing.is_str() {
        return Ok(existing);
    }
    let value = cached_str(rt, blob.string_at(id).expect("verified string index"))?;
    let existing = tuple::item(strings, index);
    if existing.is_str() {
        return Ok(existing);
    }
    // SAFETY: this private tuple never reaches Python or hashing; no borrowed slice of it
    // survives this write. The table's owner roots it while loading a string.
    unsafe { tuple::set_initial_item(rt, strings, index, value) };
    Ok(value)
}

/// The str object of a blob's string, interned when the blob says so.
fn cached_str(rt: &mut Rt, text: CachedStr<'_>) -> PyResult<Value> {
    if let Some(utf8) = text.as_str() {
        if text.kind() == compiler::cache::StrKind::Ascii {
            // SAFETY: the cache reader validated this string kind (at build time for embedded images).
            return unsafe {
                if text.interned() {
                    intern::intern_ascii(rt, utf8.as_bytes())
                } else {
                    string::from_ascii_unchecked(rt, utf8.as_bytes())
                }
            };
        }
        return if text.interned() { intern::intern_str(rt, utf8) } else { string::from_str(rt, utf8) };
    }
    let points: Vec<u32> = text.to_py_string().as_py_str().code_points().collect();
    let value = string::from_code_points(rt, &points)?;
    if text.interned() {
        intern::intern(rt, Gc::<Str>::exact(value).expect("str constant"))
    } else {
        Ok(value)
    }
}

fn prepare_lazy_js(
    vm: &mut VmThread,
    code: Gc<Code>,
    lazy: &ts::LazyJsUnit,
) -> PyResult<()> {
    let mut compiled = ts::compile_lazy_function(lazy).map_err(|error| {
        crate::import::ts_syntax_error(vm, &error, &lazy.source, &lazy.filename)
    })?;
    debug_assert_eq!(compiled.unit.argcount, code.argcount.get());
    debug_assert_eq!(compiled.unit.flags.bits(), code.flags.get());
    debug_assert_eq!(compiled.unit.first_line, code.first_line.get());
    let lazy_children = (!compiled.lazy_units.is_empty()).then(|| Arc::new(compiled.lazy_units));
    let owner = (!compiled.unit.children.is_empty()).then(|| {
        Arc::new(UnitOwner {
            children: core::mem::take(&mut compiled.unit.children),
            lazy: lazy_children,
        })
    });
    let children = owner
        .as_ref()
        .map_or(&[][..], |owner| owner.children.as_slice());
    prepare_unit(vm, code, &compiled.unit, children, owner.as_ref())
}

/// Loads a code object's constants and tables without running it or allocating its caches.
pub fn prepare(vm: &mut VmThread, code: Gc<Code>) -> PyResult<()> {
    if let Some(pending) = code.pin_pending_unit() {
        let unit = pending.unit();
        return prepare_unit(vm, code, unit, &unit.children, Some(&pending.owner));
    }
    if let Some(lazy) = code.pin_lazy_js() {
        return prepare_lazy_js(vm, code, lazy.unit());
    }
    let Some(blob) = code.pending_blob() else {
        return Ok(());
    };
    let unit = blob.unit(code.blob_unit.get()).expect("indexed code unit");
    let strings = Gc::<Tuple>::exact(code.stand_in.get()).expect("private string table");
    prepare_blob(vm, code, &blob, &unit, strings)
}

/// The root loader already has the view it used to make the shell; only a deferred unit
/// needs to look it up again. The caller's `Arc` keeps the view valid across reentrancy.
fn prepare_blob(
    vm: &mut VmThread,
    code: Gc<Code>,
    blob: &Arc<BlobImage>,
    unit: &UnitView<'_>,
    strings: Gc<Tuple>,
) -> PyResult<()> {
    // Stage the names and constants in rooted storage; `code` keeps its deferred state
    // until all allocations and any reentrant work are finished.
    abi::try_rooted(vm, 3 + unit.consts_len(), |vm, roots| {
        roots.set(0, code.value(&vm.rt));
        roots.set(1, strings.value(&vm.rt));
        let names = tuple::new_uninitialized(&mut vm.rt, unit.names().len())?;
        roots.set(2, names.value(&vm.rt));
        for (index, id) in unit.names().enumerate() {
            let name = blob_string(&mut vm.rt, blob, strings, id)?;
            // SAFETY: the names tuple is private until it is published below.
            unsafe { tuple::set_initial_item(&vm.rt, names, index, name) };
        }
        let mut intrinsics = Vec::new();
        // A JS function's source text (`Function.prototype.toString`) stays in the blob,
        // which already holds it, instead of becoming a str per prepared function. Its
        // metadata entries end the pool: length, source, optional entry pairs (bytes), the
        // record tuple. `K` holds `undefined` for it once the record confirms the entry.
        let metadata = unit.flags().contains(CodeFlags::JS | CodeFlags::JS_FUNCTION_METADATA);
        let count = unit.consts_len();
        let mut source = None;
        let mut kept = false;
        for (index, constant) in unit.constants().enumerate() {
            let constant =
                constant.map_err(|error| vm.rt.raise(Exc::SystemError, format_args!("{error}")))?;
            if let ConstView::Intrinsic(intrinsic) = constant {
                intrinsics.push((index, intrinsic));
            }
            if let Some((at, id)) = source {
                kept = index + 1 == count
                    && matches!(&constant, ConstView::Tuple(items)
                        if items.clone().nth(1).is_some_and(|item| item.index() == at));
                if !kept && !matches!(constant, ConstView::Bytes(_)) {
                    roots.set(at + 3, blob_string(&mut vm.rt, blob, strings, id)?);
                    source = None;
                }
            }
            let value = match constant {
                ConstView::Str(id) if metadata && source.is_none() && index + 3 >= count => {
                    source = Some((index, id));
                    Value::UNDEFINED
                }
                constant => {
                    constant_value(vm, blob, unit, code.filename(), strings, names, &roots[3..], constant)?
                }
            };
            roots.set(index + 3, value);
        }
        if let Some((at, id)) = source
            && !kept
        {
            let text = blob_string(&mut vm.rt, blob, strings, id)?;
            roots.set(at + 3, text);
        }
        if code.is_prepared() {
            return Ok(());
        }
        // Children made from the blob share their parent's kept input.
        if let Some(source) = code.retained() {
            for &value in &roots[3..] {
                if let Some(child) = Gc::<Code>::downcast(value) {
                    child.set_retained(&source);
                }
            }
        }
        prepare_block(vm, code, unit, &roots[3..])?;
        code.names.set(&vm.rt, code, roots[2]);
        code.set_intrinsic_constants(intrinsics.into_boxed_slice());
        code.stand_in.set_immediate(Value::UNBOUND);
        code.release_pending();
        if kept {
            code.keep_source_blob(blob);
        }
        Ok(())
    })
    .map_err(|_| vm.rt.raise(Exc::MemoryError, ErrArg::Empty))?
}

/// Prepares a code object from a native method running on a VM-owned runtime.
pub fn prepare_rt(rt: &mut Rt, code: Gc<Code>) -> PyResult<()> {
    if code.is_prepared() {
        return Ok(());
    }
    // SAFETY: only the VM constructs a deferred code object, in its own runtime.
    prepare(unsafe { VmThread::from_rt(rt) }, code)
}

/// Prepares a code tree for a reader that consumes its descendants without VM access.
pub fn prepare_tree(vm: &mut VmThread, code: Gc<Code>) -> PyResult<()> {
    rooted(vm, 1, |vm, roots| {
        roots.set(0, code.value(&vm.rt));
        prepare(vm, code)?;
        for &value in code.consts() {
            if let Some(child) = Gc::<Code>::downcast(value) {
                prepare_tree(vm, child)?;
            }
        }
        Ok(())
    })
}

/// A JS function's formal `length` from its metadata record, without making its source
/// text a str; `None` for code without the record.
pub(crate) fn js_function_length(vm: &mut VmThread, code: Gc<Code>) -> PyResult<Option<u32>> {
    if let Some(lazy) = code.pin_lazy_js() {
        return Ok(code.has_flags(CodeFlags::JS | CodeFlags::JS_FUNCTION_METADATA).then(|| lazy.unit().js_length));
    }
    let Some([length, _]) = js_function_record(vm, code)? else { return Ok(None) };
    Ok(u32::try_from(length.as_int()).ok())
}

/// The source text `Function.prototype.toString` shows for a JS function compiled from
/// source (`None` if not one), or `None` (the value) for one without source text. A text
/// that stayed in its blob ([`prepare_blob`]) is made into a str here.
pub(crate) fn js_function_source(vm: &mut VmThread, code: Gc<Code>) -> PyResult<Option<Value>> {
    if let Some(lazy) = code.pin_lazy_js() {
        if !code.has_flags(CodeFlags::JS | CodeFlags::JS_FUNCTION_METADATA) {
            return Ok(None);
        }
        let text = lazy.unit().source_slice();
        return Ok(Some(if text.is_empty() { Value::NONE } else { string::from_str(&mut vm.rt, text)? }));
    }
    let Some([_, source]) = js_function_record(vm, code)? else { return Ok(None) };
    if source.is_undefined()
        && let Some((_, blob, id)) = code.kept_source()
    {
        let text = blob.string_at(id).expect("verified string index");
        return cached_str(&mut vm.rt, text).map(Some);
    }
    Ok(Some(source))
}

/// The `(length, source)` entries of a prepared JS function's metadata record.
fn js_function_record(vm: &mut VmThread, code: Gc<Code>) -> PyResult<Option<[Value; 2]>> {
    if !code.has_flags(CodeFlags::JS | CodeFlags::JS_FUNCTION_METADATA) {
        return Ok(None);
    }
    prepare(vm, code)?;
    let Some(record) = code.consts().last().copied().and_then(Gc::<Tuple>::exact) else {
        return Ok(None);
    };
    let &[length, source, ..] = tuple::as_slice(&record) else { return Ok(None) };
    Ok(length.is_int().then_some([length, source]))
}

/// The docstring `MAKE_FUNCTION` exposes without preparing a normal function body.
pub(crate) fn function_doc(vm: &mut VmThread, code: Gc<Code>) -> PyResult<Value> {
    let index = code.docstring_index();
    if index == NO_DOCSTRING {
        return Ok(Value::NONE);
    }
    if let Some(pending) = code.pin_pending_unit() {
        match pending.unit().consts.get(index as usize) {
            Some(Constant::Str(text)) => {
                let cached = code.stand_in.get();
                if cached.is_str() {
                    return Ok(cached);
                }
                return rooted(vm, 1, |vm, roots| {
                    roots.set(0, code.value(&vm.rt));
                    let doc = unit_literal_string(&mut vm.rt, &text.as_py_str())?;
                    if code.is_prepared() {
                        return Ok(code.docstring());
                    }
                    let cached = code.stand_in.get();
                    if cached.is_str() {
                        return Ok(cached);
                    }
                    code.stand_in.set(&vm.rt, code, doc);
                    Ok(doc)
                });
            }
            Some(Constant::None) => return Ok(Value::NONE),
            _ => prepare(vm, code)?,
        }
    }
    if let Some(blob) = code.pending_blob() {
        let unit = blob.unit(code.blob_unit.get()).expect("indexed code unit");
        let strings = Gc::<Tuple>::exact(code.stand_in.get()).expect("private string table");
        match unit.constants().nth(index as usize) {
            Some(Ok(ConstView::Str(id))) => {
                return rooted(vm, 1, |vm, roots| {
                    roots.set(0, strings.value(&vm.rt));
                    blob_string(&mut vm.rt, &blob, strings, id)
                });
            }
            Some(Ok(ConstView::None)) => return Ok(Value::NONE),
            // Compiler-generated docstrings are strings; the CodeUnit interface allows
            // another constant here (including one that refers to preceding constants).
            _ => prepare(vm, code)?,
        }
    }
    Ok(code.docstring())
}

fn prepare_block(
    vm: &mut VmThread,
    code: Gc<Code>,
    unit: &UnitView<'_>,
    consts: &[Value],
) -> PyResult<()> {
    let counters = Counters::of(vm);
    code.cold_counter
        .set(SiteState::cold(vm.config().quicken).counter);
    let tops = Part::Blob(unit.live_tops());
    let parts = BlockParts {
        consts,
        canon: Part::Blob(unit.code()),
        slot_names: Part::Blob(unit.slot_names()),
        virtual_tuples: Part::Blob(unit.virtual_tuples()),
        membership: Part::Blob(unit.membership()),
        cells: Part::Blob(unit.cells()),
        exceptions: Part::Blob(unit.exceptions()),
        tops: if u8::try_from(unit.framesize()).is_ok() {
            Tops::Narrowing(tops)
        } else {
            Tops::Wide(tops)
        },
        positions: match unit.narrow_positions() {
            Some(entries) => BlockPositions::Narrow(entries),
            None => BlockPositions::Wide(Part::Blob(unit.wide_positions())),
        },
        loops: Part::Blob(unit.loops()),
        attr_names: Part::Blob(unit.attr_names()),
        field_sites: Part::Blob(unit.field_sites()),
        global_names: Part::Blob(unit.global_names()),
        call_kwnames: CallNames::Indices(Part::Blob(unit.call_kwnames())),
        iter_kinds: Part::Blob(unit.iter_sites()),
        item_count: unit.item_count(),
        steps: unit.step_sites(),
    };
    build_block(&mut vm.rt, code, &parts, counters)
}

/// Copies the frame shape and flags (no allocation).
fn set_scalars(code: Gc<Code>, unit: &UnitView<'_>) {
    let counts = [
        unit.argcount(),
        unit.posonly(),
        unit.kwonly(),
        unit.nlocals(),
        unit.framesize(),
    ];
    set_frame_shape(
        code,
        counts,
        unit.flags(),
        unit.first_line(),
        unit.docstring(),
    );
}

/// A positional-only or keyword-only parameter count as the code object keeps it. The
/// verifier bounds both (`compiler::MAX_PARAMETERS`; `posonly <= argcount`).
fn parameter_count(count: u32) -> u16 {
    u16::try_from(count).expect("verified parameter count")
}

/// Publishes the frame shape of a checked code unit.
fn set_frame_shape(
    code: Gc<Code>,
    counts: [u32; 5],
    flags: CodeFlags,
    first_line: u32,
    docstring: Option<ConstIdx>,
) {
    let [argcount, posonly, kwonly, nlocals, framesize] = counts;
    let param_base = flags.param_base();
    code.argcount.set(argcount);
    code.posonly.set(parameter_count(posonly));
    code.kwonly.set(parameter_count(kwonly));
    code.nlocals.set(nlocals);
    code.framesize.set(framesize);
    code.param_base.set(param_base as u8);
    code.locals_slot
        .set(if flags.contains(CodeFlags::OPTIMIZED) {
            NO_LOCALS_SLOT
        } else {
            (param_base - 1) as u8
        });
    code.param_count.set(flags.param_count(argcount, kwonly));
    code.first_line.set(first_line);
    code.flags.set(flags.bits());
    code.docstring
        .set(docstring.map_or(NO_DOCSTRING, ConstIdx::raw));
}

/// [`Code::call_kwnames`] of a call site without keyword names.
pub const NO_KWNAMES: u32 = u32::MAX;

const _: () = assert!(
    NO_KWNAMES == compiler::cache::NO_INDEX,
    "blobs store call sites without keyword names as `NO_KWNAMES`"
);

/// The opcode byte of a code object's entry in its execution copy until the code first runs.
///
/// It is the top of the reserved `J*` range (`abi::JIT_OPCODES`) and never an `Op`. Every
/// dispatch table's reserved-byte handler sees it at pc 0, materialises the code
/// ([`materialise`]), restores `ENTER` and runs it: the hook costs nothing once the code has
/// run.
pub const LAZY_ENTRY: u8 = 0xef;

/// The loader already walks every instruction to plan binary sites. Remember whether
/// activation has any constant-step candidates in an unused operand of the temporary
/// entry. This costs no extra code-object field and no scan for other functions.
const LAZY_HAS_UNIT_STEPS: u32 = 1 << 8;

/// The byte offset of the canonical words in `code`'s cache block (after the five cache
/// arrays, as [`materialise`] plans them) and the block's size in `Value` words.
const fn lazy_canon_layout(code: &Code) -> (usize, usize) {
    let mut plan = Planner::new();
    plan.reserve::<AttrCache>(code.attr_site_count());
    plan.reserve::<GlobalCache>(code.global_site_count());
    plan.reserve::<CallCache>(code.call_site_count());
    plan.reserve::<ItemCache>(code.item_site_count());
    plan.reserve::<IterCache>(code.iter_site_count());
    let offset = plan.reserve::<Ins>(code.canon_len());
    (offset, plan.words())
}

const _: () = assert!(
    Op::from_u8(LAZY_ENTRY).is_none(),
    "the lazy entry byte must not be an opcode"
);

/// A CPython location entry: a tagged header and, for a full location, four six-bit varints.
struct LineTableEntry {
    bytes: [u8; Self::MAX_SIZE],
    len: usize,
}

impl LineTableEntry {
    /// One header and up to six groups per varint (a signed delta between two `u32` lines
    /// or a column biased by one needs at most 33 bits).
    const MAX_SIZE: usize = 1 + 4 * 6;

    fn new(words: u8, location: Location, line: &mut u32) -> Self {
        let no_location = location == Location::NONE;
        // Use CPython's full-location form for every positioned run. It represents the
        // whole span (including line 0), without depending on the compiler's compact forms.
        let mut entry = Self {
            bytes: [0; Self::MAX_SIZE],
            len: 1,
        };
        entry.bytes[0] = (if no_location { 0xf8 } else { 0xf0 }) | (words - 1);
        if !no_location {
            let delta = i64::from(location.line) - i64::from(*line);
            *line = location.line;
            entry.varint((delta.unsigned_abs() << 1) | u64::from(delta < 0));
            entry.varint(u64::from(location.end_line.saturating_sub(location.line)));
            entry.varint(u64::from(location.col) + 1);
            entry.varint(u64::from(location.end_col) + 1);
        }
        entry
    }

    const fn varint(&mut self, mut value: u64) {
        while value >= 64 {
            self.bytes[self.len] = 64 | (value & 63) as u8;
            self.len += 1;
            value >>= 6;
        }
        self.bytes[self.len] = value as u8;
        self.len += 1;
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// A table a block receives: another code object's, or a cache blob's records.
enum Part<'a, T, const N: usize> {
    /// Copied from a code object.
    Slice(&'a [T]),
    /// Read from a blob.
    Blob(Records<'a, T, N>),
}

impl<'a, T: Record<N>, const N: usize> Part<'a, T, N> {
    /// Number of entries.
    fn len(&self) -> usize {
        match self {
            Self::Slice(items) => items.len(),
            Self::Blob(records) => records.len(),
        }
    }

    /// The entries in order.
    fn iter(&self) -> impl Iterator<Item = T> + Clone + 'a {
        let (items, records): (&'a [T], _) = match self {
            Self::Slice(items) => (*items, Records::empty()),
            Self::Blob(records) => (&[], records.clone()),
        };
        items.iter().copied().chain(records)
    }
}

impl Part<'_, Ins, 4> {
    /// Writes the words to `dst`: one block move from a slice, and from a blob whose
    /// little-endian words are the machine's representation of [`Ins`].
    ///
    /// # Safety
    /// `dst` is valid for `self.len()` writes and does not overlap the source.
    unsafe fn copy_to(&self, dst: *mut Ins) {
        match self {
            // SAFETY: caller contract.
            Self::Slice(words) => unsafe { dst.copy_from_nonoverlapping(words.as_ptr(), words.len()) },
            Self::Blob(records) if cfg!(target_endian = "little") => {
                let bytes = records.bytes();
                // SAFETY: caller contract; `Ins` is a transparent `u32`, whose little-endian
                // bytes these are, and a byte copy needs no alignment of the source.
                unsafe { dst.cast::<u8>().copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
            }
            Self::Blob(records) => {
                for (pc, word) in records.clone().enumerate() {
                    // SAFETY: caller contract: `pc < self.len()`.
                    unsafe { dst.add(pc).write(word) };
                }
            }
        }
    }
}

/// The live tops a block receives.
enum Tops<'a> {
    /// One byte per word.
    Narrow(&'a [u8]),
    /// Two bytes per word.
    Wide(Part<'a, u16, 2>),
    /// Two-byte values stored one byte per word (the frame fits a byte).
    Narrowing(Part<'a, u16, 2>),
}

/// Position records already narrowed by the blob writer, or full-width input.
enum BlockPositions<'a> {
    Narrow(Records<'a, NarrowPosition, 8>),
    Wide(Part<'a, PositionEntry, 20>),
}

impl BlockPositions<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Narrow(rows) => rows.len(),
            Self::Wide(rows) => rows.len(),
        }
    }
}

enum CallNames<'a> {
    Indices(Part<'a, u32, 4>),
    Sites(&'a [CallSite]),
}

impl CallNames<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Indices(indices) => indices.len(),
            Self::Sites(sites) => sites.len(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let (indices, sites) = match self {
            Self::Indices(indices) => (Some(indices.iter()), &[][..]),
            Self::Sites(sites) => (None, *sites),
        };
        indices.into_iter().flatten().chain(
            sites.iter().map(|site| site.kwnames.map_or(NO_KWNAMES, ConstIdx::raw)),
        )
    }
}

/// The data from which a code object's load block is built.
struct BlockParts<'a> {
    /// The initial contents of the `K` slots, already rooted.
    consts: &'a [Value],
    /// Canonical words; the execution copy starts as a copy of them.
    canon: Part<'a, Ins, 4>,
    /// Fixed-slot names.
    slot_names: Part<'a, NameIdx, 4>,
    /// Virtual tuple descriptors.
    virtual_tuples: Part<'a, VirtualTuple, 12>,
    /// Lowered membership regions.
    membership: Part<'a, MembershipRegion, 16>,
    /// Cell descriptors.
    cells: Part<'a, CellDesc, 9>,
    /// Exception table.
    exceptions: Part<'a, ExceptionEntry, 16>,
    /// Live tops.
    tops: Tops<'a>,
    /// Position table.
    positions: BlockPositions<'a>,
    /// Loop headers.
    loops: Part<'a, u32, 4>,
    /// Attribute-site names.
    attr_names: Part<'a, NameIdx, 4>,
    /// The field-defining attribute sites, ascending.
    field_sites: Part<'a, u32, 4>,
    /// Global-site names.
    global_names: Part<'a, NameIdx, 4>,
    /// The call sites' [`NO_KWNAMES`]-or-constant-index keyword names.
    call_kwnames: CallNames<'a>,
    /// Iterator-site purposes.
    iter_kinds: Part<'a, IterSite, 1>,
    /// Number of subscript sites.
    item_count: u32,
    /// [`compiler::step_sites`] of `canon`: from the blob, which stores it, or computed.
    steps: compiler::StepSites,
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
    fn of(vm: &VmThread) -> Self {
        Self {
            loop_slots: hot::scaled(vm, hot::rearm(vm.config(), true)),
            entry: hot::scaled(vm, hot::rearm(vm.config(), false)),
        }
    }
}

/// Allocates `code`'s block (one exact-size allocation: the K block with the constants,
/// the execution copy with [`LAZY_ENTRY`] at its entry, the
/// position, exception, live-top, cell, slot-name and loop tables, the site descriptors and
/// the hot counters) and publishes its tables. Allocates outside the heap, so it never
/// collects. The cache arrays are left to [`materialise`].
fn build_block(
    rt: &mut Rt,
    code: Gc<Code>,
    parts: &BlockParts<'_>,
    counters: Counters,
) -> PyResult<()> {
    let tops_len = match &parts.tops {
        Tops::Narrow(tops) => tops.len(),
        Tops::Wide(tops) | Tops::Narrowing(tops) => tops.len(),
    };
    let slots = hot::loop_slots(parts.loops.iter(), parts.loops.len());
    let lengths = [
        parts.consts.len(),
        parts.canon.len(),
        parts.slot_names.len(),
        parts.virtual_tuples.len(),
        parts.membership.len(),
        parts.cells.len(),
        parts.exceptions.len(),
        tops_len,
        parts.positions.len(),
        parts.loops.len(),
        parts.attr_names.len(),
        parts.field_sites.len(),
        parts.global_names.len(),
        parts.call_kwnames.len(),
        parts.iter_kinds.len(),
        slots,
    ];
    if lengths.iter().any(|&len| u32::try_from(len).is_err()) {
        return Err(rt.raise(Exc::SystemError, "code object table too large"));
    }
    debug_assert_eq!(
        parts.canon.iter().next().and_then(|ins| ins.op()),
        Some(Op::ENTER),
        "code starts with ENTER"
    );
    // A PC-indexed side table avoids changing the verified bytes or looking up a
    // hash on every numeric hit. Reserve only the span of specialisable instructions.
    let has_unit_steps = parts.steps.unit_steps;
    let binary_first = parts.steps.binary_first as usize;
    let binary_len = parts.steps.binary_end as usize - binary_first;
    let mut plan = Planner::new();
    let kblock = plan.reserve::<Value>(KBLOCK_HEADER_WORDS + parts.consts.len());
    let binary = plan.reserve::<JsBinSite>(binary_len);
    debug_assert_eq!(kblock, 0, "the K block starts the block (`Code::kbase`)");
    let words = plan.reserve::<Ins>(parts.canon.len());
    // Positions go narrow when every run fits (relative to the first line `load` and
    // `replace` set before building the block).
    let first_line = code.first_line();
    let narrow_positions = match &parts.positions {
        BlockPositions::Narrow(_) => true,
        BlockPositions::Wide(Part::Blob(_)) => false,
        BlockPositions::Wide(rows) => rows
            .iter()
            .all(|entry| NarrowPosition::of(&entry, first_line).is_some()),
    };
    let positions = if narrow_positions {
        plan.reserve::<NarrowPosition>(parts.positions.len())
    } else {
        plan.reserve::<PositionEntry>(parts.positions.len())
    };
    let exceptions = plan.reserve::<ExceptionEntry>(parts.exceptions.len());
    let cells = plan.reserve::<CellDesc>(parts.cells.len());
    let slot_names = plan.reserve::<NameIdx>(parts.slot_names.len());
    let virtual_tuples = plan.reserve::<VirtualTuple>(parts.virtual_tuples.len());
    let membership = plan.reserve::<MembershipRegion>(parts.membership.len());
    let loops = plan.reserve::<u32>(parts.loops.len());
    let attr_names = plan.reserve::<NameIdx>(parts.attr_names.len());
    let global_names = plan.reserve::<NameIdx>(parts.global_names.len());
    let call_kwnames = plan.reserve::<u32>(parts.call_kwnames.len());
    let field_sites = plan.reserve::<u32>(parts.field_sites.len());
    let hot = plan.reserve::<u16>(slots);
    let tops = match &parts.tops {
        Tops::Narrow(_) | Tops::Narrowing(_) => plan.reserve::<u8>(tops_len),
        Tops::Wide(_) => plan.reserve::<u16>(tops_len),
    };
    let iter_kinds = plan.reserve::<IterSite>(parts.iter_kinds.len());
    // The descriptors end the block (`Code::block_tables`).
    let tables_at = plan.reserve::<BlockTables>(1);
    let total = plan.words();
    debug_assert_eq!(tables_at + size_of::<BlockTables>(), total * size_of::<Value>());
    // Table offsets are `u32` bytes: the whole block's size must fit.
    let Ok(total_words) = u32::try_from(total) else {
        return Err(rt.raise(Exc::SystemError, "code object table too large"));
    };
    if u32::try_from(total * size_of::<Value>()).is_err() {
        return Err(rt.raise(Exc::SystemError, "code object table too large"));
    }
    let block = rt.buffer_alloc::<Value>(total)?.as_ptr();
    let base = block.cast::<u8>();
    // SAFETY: the planner reserved the block's last `BlockTables`, aligned, inside the block.
    let tables = unsafe {
        let at = base.add(tables_at).cast::<BlockTables>();
        at.write(BlockTables::EMPTY);
        &*at
    };
    // SAFETY: the planner gave every table an aligned, disjoint range inside the fresh
    // block of `total` values, and checked that every length fits `u32`; the K block comes
    // first at offset 0, 8-byte aligned like its header.
    unsafe {
        let kblock = base.add(kblock).cast::<Value>();
        let execution = base.add(words).cast::<Ins>();
        let bin_sites = base.add(binary).cast::<JsBinSite>();
        let receiver_arity = code.exact_arity();
        kblock.cast::<KBlockHeader>().write(KBlockHeader {
            entry: execution,
            fast_arity: if code.has_flags(CodeFlags::JS_THIS) { NO_FAST_ARITY } else { receiver_arity },
            receiver_arity,
            reserved: 0,
            js_bin: if binary_len == 0 {
                null_mut()
            } else {
                bin_sites.wrapping_sub(execution.add(binary_first).addr() / size_of::<Ins>())
            },
            yield_tops: [NO_YIELD_TOP; 2],
            baseline: core::ptr::null(),
            hot_mask: slots as u32 - 1,
            hot_entry: counters.entry,
            // Only JavaScript trips are paced by it (`jit::engine`'s trip window), and
            // the exact clock walks every allocation cursor.
            hot_armed_mib: if code.has_flags(CodeFlags::JS) {
                (rt.heap().stats().bytes_allocated >> 20) as u16
            } else {
                0
            },
            hot: base.add(hot).cast::<u16>(),
            code: code.value(rt),
            attr: null_mut(),
            global: null_mut(),
            call: null_mut(),
            item: null_mut(),
            iter: null_mut(),
        });
        parts
            .consts
            .as_ptr()
            .copy_to_nonoverlapping(kblock.add(KBLOCK_HEADER_WORDS), parts.consts.len());
        // The canonical words are the execution copy's until the first run changes it:
        // `materialise` (or a reader before it, `Code::canon`) copies them into the cache
        // block, so the code of the many functions that never run holds one copy.
        let len = parts.canon.len();
        code.canon_words.set(len as u32);
        parts.canon.copy_to(execution);
        for slot in 0..binary_len {
            bin_sites.add(slot).write(JsBinSite {
                state: SiteState {
                    counter: code.cold_counter.get(),
                    misses: 0,
                    respecs: 0,
                },
                action: crate::ops::js_cache::BinaryAction::None,
            });
        }
        code.words.set(execution);
        if len != 0 {
            let flags = if has_unit_steps { LAZY_HAS_UNIT_STEPS } else { 0 };
            let lazy = Ins::from_bits(flags | u32::from(LAZY_ENTRY));
            code.words.get().write(lazy);
        }
        let positions_len = parts.positions.len();
        code.narrow_positions.set(narrow_positions);
        match &parts.positions {
            // A blob row is the record's little-endian bytes (`compiler::cache`).
            BlockPositions::Narrow(rows) if cfg!(target_endian = "little") => {
                tables.narrow_position_table()
                    .place_bytes(base, positions, positions_len, rows.bytes());
            }
            BlockPositions::Narrow(rows) => {
                tables.narrow_position_table()
                    .place(base, positions, positions_len, rows.clone());
            }
            BlockPositions::Wide(rows) if narrow_positions => {
                tables.narrow_position_table().place(
                    base,
                    positions,
                    positions_len,
                    rows.iter()
                        .filter_map(|entry| NarrowPosition::of(&entry, first_line)),
                );
            }
            BlockPositions::Wide(rows) => {
                tables.positions
                    .place(base, positions, positions_len, rows.iter());
            }
        }
        let exceptions_len = parts.exceptions.len();
        tables.exceptions
            .place(base, exceptions, exceptions_len, parts.exceptions.iter());
        code.cells
            .place(base, cells, parts.cells.len(), parts.cells.iter());
        let slot_names_len = parts.slot_names.len();
        tables.slot_names
            .place(base, slot_names, slot_names_len, parts.slot_names.iter());
        tables.virtual_tuples.place(
            base, virtual_tuples, parts.virtual_tuples.len(), parts.virtual_tuples.iter(),
        );
        tables.membership.place(
            base, membership, parts.membership.len(), parts.membership.iter(),
        );
        tables.loops
            .place(base, loops, parts.loops.len(), parts.loops.iter());
        let attr_len = parts.attr_names.len();
        tables.attr_names
            .place(base, attr_names, attr_len, parts.attr_names.iter());
        let global_len = parts.global_names.len();
        tables.global_names
            .place(base, global_names, global_len, parts.global_names.iter());
        let call_len = parts.call_kwnames.len();
        tables.call_kwnames
            .place(base, call_kwnames, call_len, parts.call_kwnames.iter());
        tables.field_sites
            .place(base, field_sites, parts.field_sites.len(), parts.field_sites.iter());
        tables.hot
            .place(base, hot, slots, core::iter::repeat(counters.loop_slots));
        match &parts.tops {
            Tops::Narrow(values) => {
                tables.live_tops_narrow
                    .place(base, tops, tops_len, values.iter().copied());
            }
            Tops::Narrowing(values) => {
                tables.live_tops_narrow.place(
                    base,
                    tops,
                    tops_len,
                    values.iter().map(|top| top as u8),
                );
            }
            Tops::Wide(values) => {
                tables.live_tops_wide()
                    .place(base, tops, tops_len, values.iter());
            }
        }
        let iter_len = parts.iter_kinds.len();
        tables.iter_kinds
            .place(base, iter_kinds, iter_len, parts.iter_kinds.iter());
    }
    code.item_count.set(parts.item_count);
    code.nconsts.set(parts.consts.len() as u32);
    // The size first: with the block, `block_tables` locates the descriptors by it.
    code.block_words.set(total_words);
    code.kbase.set(block.wrapping_add(KBLOCK_HEADER_WORDS));
    rt.barrier(code);
    Ok(())
}

/// Select constant-one in-place arithmetic in the writable execution copy, never in
/// the canonical stream. Do this on first activation: code.replace(co_consts=...) has
/// finished installing the replacement pool, and no instruction has executed yet.
fn specialize_unit_steps(code: &Code) {
    let canon = code.canon();
    let constants = code.consts();
    let mut pc = 1; // ENTER
    while pc < canon.len() {
        let (core, wide, prefix) = abi::Wide::split(&canon[pc..]).expect("verified instruction");
        pc += prefix;
        let op = core.op().expect("verified instruction");
        if matches!(op, Op::IADDVK | Op::ISUBVK) {
            let k = wide.map_or_else(|| core.c(), abi::Wide::c);
            if constants[k] == const { Value::int(1).unwrap() } {
                let byte = if op == Op::IADDVK { Op::IADDVK_ONE } else { Op::ISUBVK_ONE };
                // SAFETY: pc indexes the execution copy's core word, distinct from canon.
                unsafe { code.words().add(pc).write(core.with_op(byte)) };
            }
        }
        pc += op.words();
    }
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
    // The canonical words end the block (`lazy_canon_layout`).
    let canon = plan.reserve::<Ins>(code.canon_len());
    // Every length fits `u32`: the descriptors' tables did. Table offsets are `u32` bytes.
    let total = plan.words();
    let rt = &mut vm.rt;
    if u32::try_from(total * size_of::<Value>()).is_err() {
        return Err(rt.raise(Exc::SystemError, "code object table too large"));
    }
    let block = if let Some(block) = NonNull::new(code.sites.get()) {
        // Made by `Code::canon` for a reader before the first run, uncounted until now.
        rt.heap_mut()
            .note_external_alloc(total * size_of::<Value>());
        block.as_ptr()
    } else {
        let block = rt.buffer_alloc::<Value>(total)?.as_ptr();
        if code.canon_len() != 0 {
            // SAFETY: the planner gave the words an aligned range inside the fresh block,
            // and the code has not run.
            unsafe { code.copy_canon(block.cast(), canon) };
        }
        block
    };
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
            core::iter::repeat(ItemCache {
                state,
                aux: 0,
                dict: None,
                js: null_mut(),
            }),
        );
        code.iter.place(
            base,
            iter,
            iter_len,
            (0..iter_len).map(|site| IterCache {
                site: code.iter_site_kind(site),
                fusion: 0,
                state,
                native_version: 0,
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
        (*header).attr = code.sites_table_ptr(&code.attr);
        (*header).global = code.sites_table_ptr(&code.global);
        (*header).call = code.sites_table_ptr(&code.call);
        (*header).item = code.sites_table_ptr(&code.item);
        (*header).iter = code.sites_table_ptr(&code.iter);
        let entry = code.words.get();
        if state.counter != DISABLED && entry.read().bits() & LAZY_HAS_UNIT_STEPS != 0 {
            specialize_unit_steps(&code);
        }
        entry.write(code.canon()[0]);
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
    blob: &Arc<BlobImage>,
    unit: &UnitView<'_>,
    filename: Value,
    strings: Gc<Tuple>,
    names: Gc<Tuple>,
    consts: &[Value],
    constant: ConstView<'_>,
) -> PyResult<Value> {
    let rt = &mut vm.rt;
    match constant {
        ConstView::None => Ok(Value::NONE),
        ConstView::Ellipsis => Ok(Value::ELLIPSIS),
        ConstView::Undefined => Ok(Value::UNDEFINED),
        ConstView::Filename => Ok(filename),
        ConstView::Bool(truth) => Ok(Value::from_bool(truth)),
        ConstView::Word { bigint, value } => {
            integer_output(vm, bigint)?.word(&mut vm.rt, i128::from(value))
        }
        ConstView::Limbs { bigint, negative, magnitude } => {
            integer_output(vm, bigint)?.from_digits(&mut vm.rt, negative, magnitude)
        }
        ConstView::Float(bits) => Ok(Value::from_f64(f64::from_bits(bits))),
        ConstView::Complex { real, imag } => {
            complex::new(rt, f64::from_bits(real), f64::from_bits(imag))
        }
        ConstView::Str(index) => blob_string(rt, blob, strings, index),
        ConstView::Bytes(data) => bytes::from_bytes(rt, data),
        ConstView::Tuple(items) | ConstView::Template(items) => const_tuple(rt, consts, items),
        ConstView::FrozenSet(items) => {
            let items = const_tuple(rt, consts, items)?;
            let frozenset = rt.ty(BuiltinType::FrozenSet).value(rt);
            call::call(rt, frozenset, &[items], Value::NONE)
        }
        ConstView::Slice { start, stop, step } => {
            let (start, stop, step) = (
                consts[start.index()],
                consts[stop.index()],
                consts[step.index()],
            );
            slice_object::new(rt, start, stop, step)
        }
        ConstView::Code(child) => {
            let Some(child) = unit.child(child as usize) else {
                return Err(vm
                    .rt
                    .raise(Exc::SystemError, "code constant without its unit"));
            };
            let filename = if child.filename() == unit.filename() { filename } else { Value::UNBOUND };
            let child = new_pending(vm, blob, &child, strings, filename)?;
            Ok(child.value(&vm.rt))
        }
        ConstView::Function(spec) => function_spec_value(rt, &spec),
        ConstView::KwNames(items) => name_tuple(rt, names, items),
        ConstView::DictShape(items) => {
            dict::literal_descriptor(rt, items.map(|item| (item.raw(), consts[item.index()])))
        }
        ConstView::ClassPattern {
            positional,
            keywords,
        } => {
            class_pattern_value(rt, names, positional, keywords)
        }
        ConstView::Intrinsic(intrinsic) => intrinsic_value(vm, intrinsic),
    }
}

fn class_pattern_value(
    rt: &mut Rt,
    names: Gc<Tuple>,
    positional: u32,
    keywords: impl ExactSizeIterator<Item = NameIdx>,
) -> PyResult<Value> {
    let keywords = name_tuple(rt, names, keywords)?;
    class_pattern_pair(rt, positional, keywords)
}

/// The `(positional, keywords)` pair a `MATCH_CLASS` constant holds, from its two parts.
///
/// The blob loader reifies `keywords` from name indices ([`class_pattern_value`]); the
/// `co_code` field protocol supplies it as a tuple of interned `str` already.
pub(super) fn class_pattern_pair(
    rt: &mut Rt,
    positional: u32,
    keywords: Value,
) -> PyResult<Value> {
    let Some(positional) = Value::int(i64::from(positional)) else {
        return Err(rt.raise(Exc::SystemError, "class pattern too large"));
    };
    rooted(rt, 2, |rt, slots| {
        slots.copy_from_slice(0, &[positional, keywords]);
        tuple::from_slice(rt, slots)
    })
}

/// Resolves the integer constant's primitive type once, at code-object preparation.
fn integer_output(vm: &mut VmThread, bigint: bool) -> PyResult<int::Output> {
    if !bigint {
        return Ok(int::Output::Python);
    }
    let key = &crate::js_runtime::JS_BIGINT_TYPE;
    if let Some(ty) = vm.registered_type(key) {
        return Ok(int::Output::Js(ty));
    }
    // A marshalled code object may be read before this interpreter has run JS.
    crate::js_runtime::ensure_installed(vm)?;
    crate::js_runtime::registered(&mut vm.rt, key).map(int::Output::Js)
}

/// An exact tuple of earlier constants.
fn const_tuple(
    rt: &mut Rt,
    consts: &[Value],
    items: impl ExactSizeIterator<Item = ConstIdx>,
) -> PyResult<Value> {
    let tuple = tuple::new_uninitialized(rt, items.len())?;
    for (index, item) in items.enumerate() {
        let value = consts[item.index()];
        // SAFETY: the tuple is private until it is returned.
        unsafe { tuple::set_initial_item(rt, tuple, index, value) };
    }
    Ok(tuple.value(rt))
}

/// An exact tuple of interned names.
fn name_tuple(
    rt: &mut Rt,
    names: Gc<Tuple>,
    items: impl ExactSizeIterator<Item = NameIdx>,
) -> PyResult<Value> {
    let tuple = tuple::new_uninitialized(rt, items.len())?;
    for (index, name) in items.enumerate() {
        let value = tuple::item(names, name.index());
        // SAFETY: the tuple is private until it is returned.
        unsafe { tuple::set_initial_item(rt, tuple, index, value) };
    }
    Ok(tuple.value(rt))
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
/// `inputs | base << 4 | cells << 24` (never visible to Python code); with a shared
/// environment an exact tuple of ints `(that int, slot, length, target…)`.
fn function_spec_value(rt: &mut Rt, spec: &FunctionSpec) -> PyResult<Value> {
    let encoded = (spec.base < 1 << SPEC_BASE_BITS)
        .then(|| {
            i64::from(spec.inputs.bits())
                | i64::from(spec.base) << SPEC_INPUT_BITS
                | i64::from(spec.cells) << (SPEC_INPUT_BITS + SPEC_BASE_BITS)
        })
        .and_then(Value::int);
    let Some(window) = encoded else {
        return Err(rt.raise(Exc::SystemError, "MAKE_FUNCTION spec out of range"));
    };
    let Some(env) = &spec.env else { return Ok(window) };
    let int = |value: u32| Value::int(i64::from(value)).expect("u32 fits a small integer");
    let mut items = Vec::with_capacity(ENV_SPEC_TARGETS + env.targets.len());
    items.extend([window, int(env.slot), int(env.len)]);
    items.extend(env.targets.iter().map(|&target| int(target)));
    tuple::from_slice(rt, &items)
}

/// The spec word of a trace's function whose closure is a tuple it already holds (its
/// frame's shared environment, as the first window word) rather than window cells: no
/// `MAKE_FUNCTION` constant decodes to this cell count.
pub const CLOSURE_SPEC: i64 = 1 << 45;

/// Index of the first target in an environment spec tuple, after the window int, the
/// environment's slot and its length.
pub const ENV_SPEC_TARGETS: usize = 3;

/// The first window slot of a spec's window int.
#[inline(always)]
pub(crate) fn spec_window_base(window: Value) -> usize {
    ((window.as_int() as u64 >> SPEC_INPUT_BITS) & ((1 << SPEC_BASE_BITS) - 1)) as usize
}

/// The window of a `MAKE_FUNCTION` spec without an environment: what the handlers decode.
#[derive(Clone, Copy, Debug)]
pub struct WindowSpec {
    /// Optional inputs present.
    pub inputs: FunctionInputs,
    /// First slot of the window.
    pub base: u32,
    /// Closure cells after the optional inputs.
    pub cells: u32,
}

/// Decodes the immediate int `K[C]` of a `MAKE_FUNCTION` without an environment
/// ([`function_spec`] decodes either form, allocating the targets of one with).
#[inline(always)]
pub fn window_spec(value: Value) -> WindowSpec {
    let bits = value.as_int() as u64;
    WindowSpec {
        inputs: FunctionInputs::from_bits_retain(bits as u32 & ((1 << SPEC_INPUT_BITS) - 1)),
        base: ((bits >> SPEC_INPUT_BITS) & ((1 << SPEC_BASE_BITS) - 1)) as u32,
        cells: (bits >> (SPEC_INPUT_BITS + SPEC_BASE_BITS)) as u32,
    }
}

/// Whether `value` has the form of a `MAKE_FUNCTION` spec constant.
pub fn is_function_spec(value: Value) -> bool {
    value.is_int()
        || Gc::<Tuple>::exact(value).is_some_and(|spec| {
            let items = tuple::as_slice(&spec);
            items.len() >= ENV_SPEC_TARGETS && items.iter().all(|item| item.is_int())
        })
}

/// Decodes `MAKE_FUNCTION`'s `K[C]`: the window's optional inputs, its first slot and its
/// closure-entry count, and the shared environment if any (codegen.md §1.5.2).
pub fn function_spec(value: Value) -> FunctionSpec {
    let (value, env) = match Gc::<Tuple>::exact(value) {
        Some(spec) => {
            let items = tuple::as_slice(&spec);
            let int = |item: Value| item.as_int() as u32;
            let env = compiler::EnvSpec {
                slot: int(items[1]),
                len: int(items[2]),
                targets: items[ENV_SPEC_TARGETS..].iter().map(|&item| int(item)).collect(),
            };
            (items[0], Some(env))
        }
        None => (value, None),
    };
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
        env,
    }
}

/// Materializes the internal pair for a class pattern using the public keyword tuple.
fn class_pattern_from_tuple(rt: &mut Rt, positional: u32, keywords: Value) -> PyResult<Value> {
    let positional = Value::int(i64::from(positional)).expect("u32 fits a small integer");
    rooted(rt, 1, |rt, slots| {
        slots.set(0, keywords);
        tuple::from_slice(rt, &[positional, slots[0]])
    })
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
    prepare(vm, code)?;
    let ty = vm.rt.ty(BuiltinType::Code);
    let copy = vm.rt.alloc::<Code>(ty, size_of::<Code>())?;
    for (target, source) in [
        (&copy.argcount, &code.argcount),
        (&copy.nlocals, &code.nlocals),
        (&copy.framesize, &code.framesize),
        (&copy.param_count, &code.param_count),
        (&copy.docstring, &code.docstring),
    ] {
        target.set(source.get());
    }
    copy.posonly.set(code.posonly.get());
    copy.kwonly.set(code.kwonly.get());
    copy.user_created.set(true);
    copy.param_base.set(code.param_base.get());
    copy.locals_slot.set(code.locals_slot.get());
    copy.first_line
        .set(changes.first_line.unwrap_or_else(|| code.first_line()));
    copy.flags
        .set(changes.flags.unwrap_or_else(|| code.flags()));
    copy.cold_counter
        .set(SiteState::cold(vm.config().quicken).counter);
    let counters = Counters::of(vm);
    // CPython's line table is relative to `co_firstlineno`: replacing it moves every line.
    let original_positions = code.positions();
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
            original_positions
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
        consts: code.consts(),
        canon: Part::Slice(code.canon()),
        slot_names: Part::Slice(
            changes
                .slot_names
                .as_deref()
                .unwrap_or_else(|| code.slot_names()),
        ),
        virtual_tuples: Part::Slice(code.virtual_tuples()),
        membership: Part::Slice(code.membership()),
        cells: Part::Slice(changes.cells.as_deref().unwrap_or_else(|| code.cells())),
        exceptions: Part::Slice(code.exceptions()),
        // `build_block` fills exactly one of the two live-top tables.
        tops: if code.narrow_tops() {
            Tops::Narrow(code.block_table(&code.block_tables().live_tops_narrow))
        } else {
            Tops::Wide(Part::Slice(code.block_table(code.live_tops_wide())))
        },
        positions: BlockPositions::Wide(Part::Slice(
            shifted.as_deref().unwrap_or(&original_positions),
        )),
        loops: Part::Slice(code.loops()),
        attr_names: Part::Slice(code.block_table(&code.block_tables().attr_names)),
        field_sites: Part::Slice(code.block_table(&code.block_tables().field_sites)),
        global_names: Part::Slice(code.block_table(&code.block_tables().global_names)),
        call_kwnames: CallNames::Indices(Part::Slice(code.block_table(&code.block_tables().call_kwnames))),
        iter_kinds: Part::Slice(code.block_table(&code.block_tables().iter_kinds)),
        item_count: code.item_count.get(),
        steps: compiler::step_sites(code.canon()),
    };
    let rt = &mut vm.rt;
    build_block(rt, copy, &parts, counters)?;
    if let Some((_, blob, _)) = code.kept_source() {
        copy.blob_unit.set(code.blob_unit.get());
        copy.keep_source_blob(&blob);
    }
    copy.set_intrinsic_constants(code.intrinsic_constants().into());
    if let Some(order) = code.wire_cellvars() {
        let _ = copy.analyses().wire_cellvars.set(order.into());
    }
    if changes.first_line.is_none()
        && let Some(linetable) = code.wire_linetable()
    {
        copy.analyses().wire_linetable.set(rt, copy, linetable);
    }
    for (cell, original, new) in [
        (&copy.name, code.name(), changes.name),
        (&copy.qualname, code.qualname(), changes.qualname),
        (&copy.filename, code.filename(), changes.filename),
        (&copy.names, code.names(), changes.names),
        (&copy.stand_in, code.stand_in.get(), None),
    ] {
        cell.set(rt, copy, new.unwrap_or(original));
    }
    if let Some((values, indices)) = &changes.consts {
        rooted(rt, 1, |rt, roots| {
            roots.set(0, copy.value(rt));
            patch_constants(rt, code, copy, *values, indices)
        })?;
    }
    Ok(copy)
}

/// Patches the public K entries of a replacement and rebuilds affected private constants.
fn patch_constants(
    rt: &mut Rt,
    code: Gc<Code>,
    copy: Gc<Code>,
    values: Value,
    indices: &[usize],
) -> PyResult<()> {
    let values = Gc::<Tuple>::downcast(values).expect("replacement constants are a tuple");
    let roles = wire::constant_roles(code);
    for (item, &index) in indices.iter().enumerate() {
        let mut value = tuple::item(values, item);
        if roles[index] == wire::ConstRole::ClassPattern {
            let (positional, old) = class_pattern(code.consts()[index]);
            value = if value == old {
                code.consts()[index]
            } else {
                class_pattern_from_tuple(rt, positional as u32, value)?
            };
        }
        Code::set_const(copy, rt, index, value);
    }
    // A display's layout is a derived constant, not a public K value. Rebuild it
    // from the new public keys, retaining the original indices across further copies.
    for (k, role) in roles.into_iter().enumerate() {
        if role == wire::ConstRole::DictShape {
            let indices = dict::literal_indices(code.consts()[k]).ok_or_else(|| {
                rt.raise(Exc::SystemError, "invalid dictionary literal descriptor")
            })?;
            if indices
                .iter()
                .any(|&i| copy.consts()[i as usize] != code.consts()[i as usize])
            {
                let descriptor = dict::literal_descriptor(
                    rt,
                    indices.iter().map(|&i| (i, copy.consts()[i as usize])),
                )?;
                Code::set_const(copy, rt, k, descriptor);
            }
        }
    }
    Ok(())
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

/// The position in a twin's fields tuple ([`Code::stand_in`]) of the code object it twins.
pub const TWIN_ORIGINAL: usize = 18;

/// A CPython twin of `code` (ADR 0181), cached on `code` ([`Code::cached_twin`]).
///
/// The twin is a copy that runs `code`'s instructions and whose attributes report `fields`,
/// the 18 `types.CodeType` fields of the code object CPython builds for the same source.
///
/// # Errors
/// Allocation failure.
pub fn new_twin(vm: &mut VmThread, code: Gc<Code>, fields: &[Value; 18]) -> PyResult<Gc<Code>> {
    let copy = build_twin(vm, code, fields)?;
    code.analyses().twin.set(&vm.rt, code, copy.value(&vm.rt));
    Ok(copy)
}

/// Restores a twin reporting `fields` without changing the original's source-derived cache.
pub(crate) fn build_twin(
    vm: &mut VmThread,
    code: Gc<Code>,
    fields: &[Value; 18],
) -> PyResult<Gc<Code>> {
    rooted(vm, 1, |vm, roots| {
        let mut items = [Value::NONE; TWIN_ORIGINAL + 1];
        items[..TWIN_ORIGINAL].copy_from_slice(fields);
        items[TWIN_ORIGINAL] = code.value(&vm.rt);
        // `fields` are the caller's roots; the tuple is ours while the copy allocates.
        roots.set(0, tuple::from_slice(&mut vm.rt, &items)?);
        let changes = CodeReplace {
            filename: Some(fields[10]),
            ..CodeReplace::default()
        };
        let copy = replace(vm, code, &changes)?;
        copy.stand_in.set(&vm.rt, copy, roots[0]);
        Ok(copy)
    })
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

/// The code a function runs once `PyFunction_SetVectorcall` gave it a C entry (ADR 0059).
///
/// It is `def _(*args, **kwargs): return callee(args, kwargs)`, named, placed and numbered like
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
        return Err(vm.rt.raise(
            Exc::SystemError,
            "the vectorcall trampoline has no function",
        ));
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
