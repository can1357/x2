# Inline caches and quickening (Phase 6)

PLAN.md §2.6 ("Inline caches", "Quickening"), reports/00-synthesis.md §3.4, Gate 6. This page is
what the slice owners (attribute load/store/method: VmAccess; calls: VmCalls; items and
iteration: VmPattern) code against. The infrastructure lives in `crates/vm/src/quicken.rs`
(protocol, statistics), `crates/vm/src/code.rs` (records) and `crates/vm/src/dispatch.rs`
(counting and stress drivers); `LOAD_GLOBAL_CACHED` (`crates/vm/src/ops/globals_cached.rs`, plus
its hook in the canonical `LOAD_GLOBAL`) is the complete pattern slice.

## 1. Site arrays

Every `Code` owns five per-kind site arrays, filled at load from the compiler's `CodeUnit::sites`
(one record per site operand; the compiler numbers sites per kind):

| Kind | Record | Operand that indexes it | Canonical users |
|---|---|---|---|
| attr | `AttrCache` | `I_ATTR` (C of `LOAD_ATTR`/`STORE_ATTR`/`DELETE_ATTR`/`LOAD_METHOD`) | attribute ops |
| global | `GlobalCache` | `I_GLOBAL` (D of `LOAD_GLOBAL`, …) | global ops |
| call | `CallCache` | the call's X word (`I_CALL`) | `CALL`, `CALL_KW`, `CALL_METHOD`, `CALL_EX` |
| item | `ItemCache` | the X word (`I_ITEM`) | `GET_ITEM`, `SET_ITEM`, `DEL_ITEM` |
| iter | `IterCache` | `I_ITER` | `GET_ITER`, `ITER_NEXT` |

A handler reaches its record from `KBASE` in O(1): `kbase[-6]` is the code, `kbase[-5..-1]` the
five array pointers (`KBlockHeader { code, attr, global, call, item, iter }`).
`code::{attr_site, global_site, call_site, item_site, iter_site}(st: &St, index) -> *mut Record`
return the record, unchecked (H3: the verifier checked the operand).

## 2. Records

Records are plain `#[repr(C)]` structs, read and written **through the raw `*mut` pointer**
(never hold a `&`/`&mut` to a record across anything that can run Python). An immutable part is
written at load (name, keyword names, iteration site); the rest belongs to quickening. Raw object
pointers are allowed (the heap never moves) but are stored as `Value`s in `cached` fields, which
the owning `Code` traces; after writing a heap `Value` into a record, call `rt.barrier(code)` on
the owning `Gc<Code>` (G3).

```rust
#[repr(C)] pub struct SiteState { pub counter: u16, pub misses: u8, pub respecs: u8 }

#[repr(C)] pub struct AttrCache {
    pub name: Value,         // immutable: the interned name
    pub state: SiteState,
    pub type_version: u32,   // guard: type(obj).version
    pub index: u32,          // inline-value index | field index | NoDict field (u32::MAX = none) | module entry index
    pub aux_version: u32,    // descriptor class version | class version | instance/module namespace keys_version
    pub cached: Value,       // method function / class attribute value (traced)
    pub form: u8,            // opcode byte of the last monomorphic plan written (0: none)
    pub type_addr: usize,    // address of that plan's receiver type (identity only)
    pub poly: *mut PolyAttr, // LOAD_ATTR_POLY entries (null until the first polymorphic install)
}
pub const POLY_WAYS: usize = 4;
#[repr(C)] pub struct PolyEntry { pub type_addr: usize, pub type_version: u32, pub index: u32, pub aux_version: u32, pub form: u8, pub cached: Value }
#[repr(C)] pub struct PolyAttr { pub len: u32, pub entries: [PolyEntry; POLY_WAYS] }
#[repr(C)] pub struct GlobalCache {
    pub name: Value,         // immutable
    pub state: SiteState,
    pub globals_version: u32,   // guard: globals dict keys_version
    pub builtins_version: u32,  // guard when the name lives in builtins; 0 = it lives in globals
    pub slot: *const Value,     // the name's entry value slot (dict::value_slot) in the dict that holds it
}
#[repr(C)] pub struct CallCache {
    pub kwnames: Value,      // immutable: CALL_KW's names tuple, else None
    pub state: SiteState,
    pub version: u32,        // guard: Function.version (PY_EXACT forms), metatype version (class
                             // calls), receiver exact type version (CALL_METHOD_NATIVE)
    pub aux: u32,            // the calls slice's word
    pub cached: Value,       // the callee (traced)
    pub class_version: u32,  // class calls: the class's version
    pub init: Value,         // class calls: the Python __init__ (CONT_INIT; traced)
}
#[repr(C)] pub struct ItemCache { pub state: SiteState, pub aux: u32 }
#[repr(C)] pub struct IterCache { pub site: IterSite, pub state: SiteState }
```

**Guard sources.** None needs explicit invalidation: a changed object no longer matches.
- `Type.version` (objects, `Rt::new_type_version`): globally unique; re-assigned whenever the
  type, any base or its MRO changes (type `__setattr__`/`__delattr__` for any name, `__bases__`,
  propagation to subclasses, `__abstractmethods__`, `__annotations__`, `__module__`, `__doc__`,
  `__type_params__`), and when an instance adds a shared key equal to a class attribute.
  `__class__` assignment changes the type pointer instead. 0 = exhausted, never specialise.
- `Dict.keys_version` (objects, same counter, so unique across dicts *and* types): re-assigned on
  every key insertion or deletion and every storage change, not on a value update. Equal version
  ⇒ the same dict with the same entry positions; hits reload the **live value**
  (`dict::str_entry_index(dict, key: Gc<Str>) -> Option<u32>` at specialisation,
  `unsafe dict::value_at(dict, index: u32) -> Value` on the hit, or the address
  `unsafe dict::value_slot(dict, index) -> *const Value` cached by `LOAD_GLOBAL_CACHED`, valid
  for as long as the version is unchanged; owner ObjMappings).
- `Function.version` (vm): new on `__code__`, `__defaults__`, `__kwdefaults__`, `__closure__`
  assignment.
- No generator ever issues `u32::MAX` = `quicken::POISON`, and a specialised record never holds
  0, so a version guard is one compare.
- Type-check-only forms (`GET_ITEM_LIST_INT`, `ITER_NEXT_RANGE`, …) keep no guard data: the exact
  type check is the guard.

**Instance attributes** (agreed with ObjTypes; objects-api.md §15: per-class split keys with
inline values). At specialisation the canonical slow path asks `attrs::probe_load(rt, obj, name)
-> PyResult<LoadPlan>` (`probe_store`, `probe_method` likewise; plain data, no Python, no raise for
a missing attribute) and maps the plan:

| Plan | Form | Record | Hit |
|---|---|---|---|
| `LoadPlan::InlineValue { type_version, index }` | `LOAD_ATTR_DICT` | `type_version`, `index` | version compare, `instance::inline_value_unchecked(obj, index)` (the version proves an Instance; `None` → miss) |
| `LoadPlan::DictValue { type_version, keys_version, index }` | `LOAD_ATTR_NAMESPACE` | `type_version`, `aux_version` = keys version, `index` | `attrs::dict_value` reloads the current namespace and live value |
| `LoadPlan::Field { type_version, field }` | `LOAD_ATTR_SLOT` | `type_version`, `index` = field | version compare, `instance::field` (`UNBOUND` → miss) |
| `StorePlan::Field` | `STORE_ATTR_SLOT` | as above | `instance::set_field` |
| `StorePlan::InlineValue` | `STORE_ATTR_DICT` | `type_version`, `index` | `instance::set_inline_value_unchecked(...) -> bool` (false → miss) |
| `StorePlan::DictValue` | `STORE_ATTR_NAMESPACE` | `type_version`, `aux_version` = keys version, `index` | `attrs::set_dict_value` guards before overwriting the live entry |
| `MethodPlan::Method { type_version, function, shadow }` | `LOAD_METHOD_FUNC` | `type_version`, `cached` = function, `index` = NoDict field or `u32::MAX` | `attrs::method_hit(rt, obj, type_version, shadow)` |
| `TypeAttribute` | `LOAD_ATTR_CLASS` | `type_version`, nonzero `aux_version` = class version, `cached` = value | metatype and receiver-class version compares |
| `ClassValue` | `LOAD_ATTR_CLASS` | `type_version`, `aux_version` = 0, `index` = NoDict field or `u32::MAX`, `cached` = value | `attrs::method_hit`, including the instance shadow guard |
| module attribute (module namespace exact dict) | `LOAD_ATTR_MODULE` | `aux_version` = namespace keys version, `index` | keys version compare, `dict::value_at` |
| `LoadPlan::Property` | `LOAD_ATTR_PROPERTY` | `type_version`, `cached` = exact Python getter with fast arity 1 | type/version and accessor arity guards, then run getter as a driver frame |
| `StorePlan::Property` | `STORE_ATTR_PROPERTY` | `type_version`, `cached` = exact Python setter with fast arity 2 | type/version and accessor arity guards, then run setter as a driver frame |
| `Descriptor`, other `Property` accessors, `Generic` | not specialised now | | |

`LOAD_ATTR_DICT`/`STORE_ATTR_DICT` serve inline storage only (`aux_version = 0`);
`LOAD_ATTR_NAMESPACE`/`STORE_ATTR_NAMESPACE` serve a materialised `__dict__` entry (nonzero
namespace keys version), so neither hit branches on the storage kind. The module form is installed only for an
exact builtin module using the native PEP 562 getter, with no MRO attribute of that name
that could take precedence over its namespace. Method/class-value plans whose NoDict
guard already fails on the sampled instance are rejected instead of installing an
immediately missing record. The generic operation completes before probing; an internal
probe failure counts as a failed optimization and cannot turn that successful operation
into a Python error.

## 3. Quickened families

Only the **opcode byte of the core word** changes (the first word, or the word after a `WIDE`
prefix), and only between a canonical opcode and the forms the abi opcode table declares for it
(`Op::canonical()`); the quickened set is defined by the table, not by a byte range (ADR 0017).
Operands, X words, jumps and live tops (per word) are identical within a family, so the
verifier's view and the live-top table stay valid.

| Canonical | Quickened forms | Slice |
|---|---|---|
| `LOAD_ATTR` | `LOAD_ATTR_SLOT` d0, `LOAD_ATTR_DICT` d1 (inline values), `LOAD_ATTR_NAMESPACE` c9 (`__dict__` entry), `LOAD_ATTR_CLASS` cf, `LOAD_ATTR_MODULE` df, `LOAD_ATTR_PROPERTY` cd (`LoadPlan::Property` with a plain Python getter: `type_version`, `cached` = getter; runs the getter as a frame of this driver, `frame::enter_py_above`), `LOAD_ATTR_POLY` ca (up to `POLY_WAYS` instance plans keyed by receiver type version; see "Polymorphic loads" below, ADR 0018) | VmFoundation |
| `STORE_ATTR` | `STORE_ATTR_SLOT` d2, `STORE_ATTR_DICT` de (inline values), `STORE_ATTR_NAMESPACE` c8 (`__dict__` entry), `STORE_ATTR_PROPERTY` cc (setter frame, result discarded through a `CONT_DISCARD` frame) | VmFoundation |
| `LOAD_METHOD` | `LOAD_METHOD_FUNC` dc, `LOAD_METHOD_MODULE` c6 (a module attribute, `math.sin`: the `LOAD_ATTR_MODULE` guard, writes the value and `NO_SELF`) | VmFoundation |
| `LOAD_GLOBAL` | `LOAD_GLOBAL_CACHED` d3 | foundation (pattern, landed) |
| `CALL` | `CALL_PY_EXACT` d4, `CALL_NATIVE` d5 | VmCalls |
| `CALL_METHOD` | `CALL_METHOD_PY_EXACT` d6, `CALL_METHOD_NATIVE` cb (a method descriptor on a receiver whose exact type version is `version`, or with `aux` = NO_SELF window a bound builtin function such as `math.sin` reached by `LOAD_METHOD_MODULE`, guarded by identity alone; `cached` = the callable; the hit runs `descr::call_def`, falling back to `descr::call_native` when the arguments do not fit) | VmFoundation |
| `GET_ITEM` | `GET_ITEM_LIST_INT` d7, `GET_ITEM_TUPLE_INT` d8, `GET_ITEM_DICT` dd | VmPattern |
| `ITER_NEXT` | `ITER_NEXT_LIST` d9, `ITER_NEXT_TUPLE` da, `ITER_NEXT_RANGE` db, `ITER_NEXT_GEN` ce (exact generator, resumed in the current driver: `generator::resume_from_iter`), `ITER_NEXT_STR` c7 (str iterator over a one-byte-wide string: `seqiter::str_next`, shared one-character strings) | VmFoundation |

No quickened forms for `SET_ITEM`, `GET_ITEM_K`, `BR_CMP_*`, arithmetic or truth tests: their
handlers have inline fast paths instead (exact list/tuple with an immediate int and exact dict
for `GET_ITEM_K`; immediate numbers, exact strings for `==`/`!=`, and membership in an exact
set, frozenset or dict for the comparisons; plain Python dunders run as frames,
`frame::enter_py_above`/`enter_operator`). `BUILD_SLICE` fuses with a following narrow
`GET_ITEM`/`SET_ITEM` keyed by its result on an exact list when that register is dead after
the subscript (live tops of the next instruction and of a covering handler): one
`list::get_slice`/`set_slice` call, no slice object, errors raised at the subscript. Nothing installs a form whose handler has not landed
(a slice only installs its own forms; there is no registry).

**Polymorphic loads (`LOAD_ATTR_POLY`, ADR 0018), the one exception to "monomorphic only".**
Only `LOAD_ATTR`, only instance plans (`LOAD_ATTR_SLOT`, `LOAD_ATTR_DICT`, `LOAD_ATTR_NAMESPACE`, `LOAD_ATTR_CLASS`
with `aux_version == 0`). A site goes polymorphic when it re-specialises (after `MISS_LIMIT`
misses, `respecs >= 1`) for a receiver *type* (`type_addr`) other than the one its last
monomorphic plan (`form`, `type_version`, `index`, `aux_version`, `cached`) recorded (the same type
with a new version re-specialises monomorphically): that plan and the new one
become the first two entries of a lazily allocated `PolyAttr` (one `buffer_alloc`, released with
the code; entries' `cached` traced by the code). A polymorphic site that re-specialises again
replaces the entry for the same type, appends while fewer than `POLY_WAYS` are in use,
or restarts from the new entry alone when full; every install counts against `MAX_RESPECS`, so a
megamorphic site ends `DISABLED` as before. The hit: one type-version read, a linear scan of at
most four entries comparing `type_version`, then that entry's monomorphic hit check (the same
helpers as the monomorphic forms); a miss is a normal `miss` + canonical `LOAD_ATTR`. Under
`--deopt-stress` a poisoned install writes `POISON` into the entry it added; under
`--no-quicken` nothing is installed. Statistics count `LOAD_ATTR_POLY` as an `attr` form like
any other (`hits` = its executions − misses), so the hit rate keeps its meaning.

## 4. The protocol (`crate::quicken`)

`SiteState::counter`: `0..=` a back-off count of canonical executions until the next attempt
(records start at 0: the first execution attempts; `DISABLED` from the start under
`--no-quicken`); `SPECIALISED = 0xFFFE` while the byte is quickened; `DISABLED = 0xFFFF` forever
generic. `misses`: guard misses while specialised, failed attempts while generic. `respecs`:
specialisations so far.

```rust
pub const SPECIALISED: u16; pub const DISABLED: u16; pub const POISON: u32 = u32::MAX;
pub const MISS_LIMIT: u8 = 8; pub const MAX_RESPECS: u8 = 4; pub const MAX_ATTEMPTS: u8 = 6;
pub unsafe fn due(state: *mut SiteState) -> bool;                                   // inline
pub unsafe fn install(th: *mut Thread, at: *const Ins, form: Op, state: *mut SiteState);
pub unsafe fn failed(th: *mut Thread, state: *mut SiteState, canonical: Op);
pub unsafe fn miss(th: *mut Thread, at: *const Ins, state: *mut SiteState);
pub unsafe fn poisoned(th: *mut Thread) -> bool;
pub unsafe fn core_word(at: *const Ins) -> *mut Ins;
```

None of these allocates, raises or runs Python: call them directly, not through `slow!`. `at` is
the instruction start (`o.start()`, the `WIDE` prefix if any).

1. **Specialise** (canonical form, after the operation succeeded; before or after writing its
   output, as long as specialisation cannot change the result): `if due(state)` → inspect the
   operands → write the guard data, then `install(th, at, FORM, state)`; or `failed(th, state,
   CANONICAL)` (back-off `16 << attempts`; `DISABLED` after `MAX_ATTEMPTS`). `due` is the only
   per-execution cost quickening adds to canonical forms (one compare; a decrement while counting
   down).
2. **Hit** (quickened form): guards first, before any visible effect; a hit performs the
   operation without touching the record's mutable part.
3. **Miss**: `miss(th, at, state)` then run the **canonical body** once with the same operands
   (`return ops::CANONICAL(st, o)`): it produces exactly the canonical result. At `MISS_LIMIT`
   misses `miss` rewrites the byte back and sets the counter to 0, so that canonical execution
   re-specialises for the new receiver.
4. **Give up**: a site specialised `MAX_RESPECS` times that misses out again becomes `DISABLED`:
   generic forever.

## 5. Modes and statistics

`VmConfig { quicken: Quicken::{On, Off, DeoptStress}, deopt_seed: u64 (default 0x5eed),
cache_stats: bool }`. CLI: `--no-quicken`, `--deopt-stress`, `--deopt-seed=N` (decimal or `0x`
hex, up to 64 bits), `--cache-stats`; the corpus runner passes them through (`X2_FLAGS`).

- **`--no-quicken`**: every record starts `DISABLED`; no form is ever installed.
- **`--deopt-stress`** (seeded xorshift in `VmThread`), two mechanisms, no cost in normal runs:
  - *poisoning*: when `poisoned(th)` (probability ½) a slice writes `POISON` as its version guard,
    or, for type-check-only forms, installs a sibling form of the same family that cannot match;
    `MISS_LIMIT` is 1 and nothing is ever `DISABLED`, so sites cycle specialise → miss →
    canonical → re-specialise;
  - *driver*: the `STRESS` threaded table and the `DEOPT` `match` driver run, on a coin flip, the
    canonical opcode's handler for a quickened byte (same operands); the record is untouched, so
    this exercises the canonical fallback mid-stream without counting misses.
- **`--cache-stats`**: the thread runs the `COUNTING` threaded table / `COUNT` `match` driver,
  which count executions per opcode byte (not under `--step-reenter`); an exit hook prints on
  stderr, after `atexit` callbacks and the final flush, exactly one line per site kind:
  `cache-stats kind=<attr|global|call|item|iter> specialised=N failed=N hits=N misses=N
  despecialised=N disabled=N hit_rate=R` (decimal integers; `hits` = executions of the kind's
  quickened forms − `misses`; `R` a percentage with one decimal, or `-`). Tests read the same
  counters: `vm.cache_stats() -> Option<&quicken::CacheStats>`, `stats.kinds[SiteKind::K as
  usize]` (`specialised failed misses despecialised disabled`),
  `stats.quickened_executions(SiteKind::K)`.

## 6. Interactions

- **Canonical words.** `Code::canon()` is never quickened: `code.replace`, marshal and the
  verifier see canonical opcodes only; quickening rewrites `Code::words()` (the execution copy).
  `code.replace` builds a fresh execution copy (all sites cold).
- **Live tops** are per word and identical within a family.
- **`--step-reenter`**: the byte may be rewritten while its instruction executes; the next
  dispatch reads the new byte. No state lives outside the record and the word.
- **Generators**: a suspended generator resumes into the shared execution copy and runs whatever
  byte is there.
- **Exceptions**: a quickened form raises only through the canonical body (misses) or through its
  own `slow!` with the canonical op's exact messages.
- **GC**: records are traced by their `Code` (`name`, `kwnames`, `cached`); a collection keeps
  caches; guards make stale entries harmless.
- **Phase 9 (JIT)**: quickened bytes double as type feedback (`Op::canonical()` plus the record).

## 7. Slice checklist

A slice provides: its quickened bodies (`#[inline(always)] pub unsafe fn NAME(st: &mut St, o: impl
Operands) -> Ctl`, guards first, miss path as §4.3); the specialisation step in the canonical
form; its `pub use` line in `ops.rs`; and tests in the three
modes asserting results, rewritten words (`code.at(pc)`) and the real counters. Acceptance: all
corpus tiers with quickening on, `--no-quicken` and `--deopt-stress`; ≥ 90 % hit rate on its kind
across the benchmark suite (`--cache-stats`).

## 8. Dictionary entry access and version invariants

- `dict::str_entry_index(dict: Gc<Dict>, key: Gc<Str>) -> Option<u32>` finds the same entry
  as `dict::get_str`, without allocation or Python. A miss or an index above `u32::MAX`
  returns `None`.
- `unsafe dict::value_at(dict: Gc<Dict>, index: u32) -> Value` is an inline live-value load.
- `unsafe dict::set_value_at(rt: &Rt, dict: Gc<Dict>, index: u32, value: Value)` is an inline,
  barriered existing-value store. It preserves `keys_version`; an actual value change bumps
  the separate reentrancy mutation epoch so an interrupted equality probe restarts.
- Both unsafe accessors require an index obtained on the **same dict**, with its recorded
  **nonzero** `keys_version` still matching. They handle both entry layouts. Deletion always
  changes the version, so a deleted entry is never visible under this contract.
- `dict::lookup_fast(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<Value>>` is a
  one-shot, allocation-free/no-Python probe for immediate ints/bools/floats and exact strings.
  `None` is a guard miss; `Some(None)` is a proven absent key; `Some(Some(v))` is a hit.
  Collisions needing user equality return a guard miss without calling it. Bytes, tuple and
  bigint query keys currently use the canonical fallback. No backing-table pointer escapes.

`keys_version` uses the runtime's **same allocator as type versions**, including empty dict
construction. Nonzero tags are never reused across dictionaries or types within that runtime.
Key insertion, deletion (`del`, `pop`, `popitem`, conditional or cached-hash deletion), rebuild
(resize, compaction, layout conversion), and storage-replacing `clear` assign fresh versions.
Merges/updates adding keys use those paths; copy/empty-target-merge replaces storage with a
fresh version and never copies the source's version. Existing-value replacement keeps the key
version. A clear of a genuinely empty, allocation-free dict is a no-op and keeps its version.

Replacing an instance's `__dict__` with a different dictionary reassigns the **incoming**
dictionary's version; assigning the same dictionary is a no-op. Deleting the namespace unsets
the binding; its next materialisation creates a fresh uniquely versioned dict. A cache handler
must reload the current namespace before checking its version, even if the old dict remains
alive. These rules also apply after an ordinary instance materialises its inline attributes.

The last assignable tag is `u32::MAX - 1`; `u32::MAX` is reserved for `quicken::POISON`.
On exhaustion the allocator returns zero permanently, without wrapping or recycling tags.
New dictionaries and subsequent structural mutations are then uncacheable; **zero never
matches a cache guard**. An unchanged existing dict may retain its earlier nonzero version
until its next structural mutation.
