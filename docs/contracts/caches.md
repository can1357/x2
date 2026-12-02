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
    pub cached: Value,       // method function / class attribute value (weak while type_version guards it)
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
    pub cached: Value,       // the callee (traced; weak for class plans: class_version != 0)
    pub class_version: u32,  // class calls: the class's version; Python receiver plans: the
                             // callable instance's type version
    pub init: Value,         // class calls: the Python __init__ (CONT_INIT; weak like cached)
    pub perm: [u8; 8],       // CALL_KW_PY_EXACT: parameter slot of each keyword value
    pub construct: Option<typeops::DirectConstruct>, // CALL_BUILTIN_TYPE: direct constructor
}
#[repr(C)] pub struct ItemCache {
    pub state: SiteState,
    pub aux: u32,              // slice-fusion verdict or constant-key dict entry index
    dict: Option<DictGuard>,   // shape (across dicts) or keys version (one dict)
    js: *mut JsCache,
}
#[repr(C)] pub struct IterCache { pub site: IterSite, pub state: SiteState }
```

**Guard sources.** None needs explicit invalidation: a changed object no longer matches.
- `Type.version` (objects, `Rt::new_type_version`): globally unique; re-assigned whenever the
  type, any base or its MRO changes (type `__setattr__`/`__delattr__` for any name, `__bases__`,
  propagation to subclasses, `__abstractmethods__`, `__annotations__`, `__module__`, `__doc__`,
  `__type_params__`), and when an instance adds a shared key equal to a class attribute.
  `__class__` assignment changes the type pointer instead. 0 = exhausted, never specialise.
- `Dict.keys_version` (objects, same counter, so unique across dicts *and* types): dropped to 0
  on every key insertion or deletion and every storage change (not on a value update), and
  re-assigned from the counter only when a cache asks (`dict::keys_version(rt, dict)`, 0 = do
  not cache), so uncached dict churn never exhausts the counter. Equal version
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
| `LoadPlan::Field { type_version, field }` | `LOAD_ATTR_SLOT` | `type_version`, `index` = field, `aux_version` = 1 when the sampled receiver is an `Instance` whose type's layout has the field, else 0 | version compare, then `instance::field_unchecked` (`aux_version` 1) or `instance::field` (`UNBOUND` → miss) |
| `StorePlan::Field` | `STORE_ATTR_SLOT` | as above | `instance::set_field_unchecked` or `instance::set_field` |
| `StorePlan::InlineValue` | `STORE_ATTR_DICT` | `type_version`, `index` | `instance::set_inline_value_unchecked(...) -> bool` (false → miss) |
| `StorePlan::DictValue` | `STORE_ATTR_NAMESPACE` | `type_version`, `aux_version` = keys version, `index` | `attrs::set_dict_value` guards before overwriting the live entry |
| `MethodPlan::Method { type_version, function, shadow }` | `LOAD_METHOD_FUNC` | `type_version`, `cached` = function, `index` = NoDict field or `u32::MAX` | `attrs::method_hit(rt, obj, type_version, shadow)` |
| several `MethodPlan::Method` for distinct receiver types | `LOAD_METHOD_POLY` | `poly` entries with form `LOAD_METHOD_FUNC` (see "Polymorphic loads") | entry by type version, then `attrs::method_hit` |
| `TypeAttribute` | `LOAD_ATTR_CLASS` | `type_version`, nonzero `aux_version` = class version, `cached` = value | metatype and receiver-class version compares |
| `ClassValue` | `LOAD_ATTR_CLASS` | `type_version`, `aux_version` = 0, `index` = NoDict field or `u32::MAX`, `cached` = value | `attrs::method_hit`, including the instance shadow guard |
| module attribute (module namespace exact dict) | `LOAD_ATTR_MODULE` | `aux_version` = namespace keys version, `index` | keys version compare, `dict::value_at` |
| `LoadPlan::NativeGetter { type_version, descriptor }` | `LOAD_ATTR_GETSET` | `type_version`, `cached` = the builtin `getset_descriptor` | version compare, then `descr::getset_get(rt, descriptor, obj)` in the generic variant (the getter may allocate or raise) |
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
| `LOAD_ATTR` | `LOAD_ATTR_SLOT` d0, `LOAD_ATTR_DICT` d1 (inline values), `LOAD_ATTR_NAMESPACE` c9 (`__dict__` entry), `LOAD_ATTR_CLASS` cf, `LOAD_ATTR_MODULE` df, `LOAD_ATTR_PROPERTY` cd (`LoadPlan::Property` with a plain Python getter: `type_version`, `cached` = getter; runs the getter as a frame of this driver, `frame::enter_py_above`), `LOAD_ATTR_POLY` ca (up to `POLY_WAYS` instance plans keyed by receiver type version; see "Polymorphic loads" below, ADR 0018), `LOAD_ATTR_GETSET` be (a builtin getset descriptor of a base of the receiver's type: `exc.args`, `obj.__class__`) | VmFoundation, VmCore |
| `STORE_ATTR` | `STORE_ATTR_SLOT` d2, `STORE_ATTR_DICT` de (inline values), `STORE_ATTR_NAMESPACE` c8 (`__dict__` entry), `STORE_ATTR_PROPERTY` cc (setter frame, result discarded through a `CONT_DISCARD` frame) | VmFoundation |
| `LOAD_METHOD` | `LOAD_METHOD_FUNC` dc, `LOAD_METHOD_MODULE` c6 (a module attribute, `math.sin`: the `LOAD_ATTR_MODULE` guard, writes the value and `NO_SELF`), `LOAD_METHOD_POLY` c3 (up to `POLY_WAYS` `LOAD_METHOD_FUNC` plans keyed by receiver type version; same output window) | VmFoundation, VmCore |
| `LOAD_GLOBAL` | `LOAD_GLOBAL_CACHED` d3 | foundation (pattern, landed) |
| `CALL` | `CALL_PY_EXACT` d4, `CALL_NATIVE` d5, `CALL_BUILTIN_TYPE` bf (see "Call forms" below) | VmCalls, VmCallFast |
| `CALL_KW` | `CALL_KW_PY_EXACT` c0 (see "Call forms" below) | VmCallFast |
| `CALL_METHOD` | `CALL_METHOD_PY_EXACT` d6 (see "Call forms" below), `CALL_METHOD_NATIVE` cb (a method descriptor on a receiver whose exact type version is `version`, or with `aux` = NO_SELF window a bound builtin function such as `math.sin` reached by `LOAD_METHOD_MODULE`, guarded by identity alone, or a JavaScript prototype method taking the receiver first (`"a".padStart(8)`, `js_runtime::native_takes_this`) guarded by identity and the receiver's exact type version, its body getting the whole window; `cached` = the callable; the hit runs `descr::call_def`, falling back to `descr::call_native` when the arguments do not fit) | VmFoundation |
| `GET_ITEM` | `GET_ITEM_LIST_INT` d7, `GET_ITEM_TUPLE_INT` d8, `GET_ITEM_DICT` dd (an exact dict or a subclass instance whose `__getitem__` is dict's, `dict::base_slot`, re-checked per execution; first probe slot inline, `dict::probe_first`; then `dict::lookup_fast` in the generic variant before a miss counts; a key decided absent is no miss: an exact dict raises `KeyError` in the canonical body, a subclass instance's plain Python `__missing__` runs as a frame of the driver, any other one through `dict::missing`), `GET_ITEM_STR_INT` c1 (exact str, in-range immediate int; a latin-1 code point is `string::char_at`'s shared one-character string, any other character is built in the generic variant and is not a miss) | VmPattern, VmCore |
| `SET_ITEM` | `SET_ITEM_LIST_INT` c5 (exact list, in-range immediate int: `list::index_for` + `list::set_item_unchecked`; a leaf: an owner with `WATCH` set bails to the generic variant, so the barrier's slow call folds away), `SET_ITEM_DICT` c4 (an exact dict or a subclass instance whose `__setitem__` is dict's: the fast variant overwrites a key found in its first probe slot of an unwatched dict, `dict::store_first_unwatched`, a leaf; otherwise `dict::set_fast` in the generic variant, a key hashing and comparing without Python, which may grow the table; `None` → miss) | VmCore |
| `ITER_NEXT` | `ITER_NEXT_LIST` d9, `ITER_NEXT_TUPLE` da, `ITER_NEXT_RANGE` db, `ITER_NEXT_GEN` ce (exact generator, resumed in the current driver: `generator::resume_from_iter`), `ITER_NEXT_STR` c7 (str iterator over a one-byte-wide string: `seqiter::str_next`, shared one-character strings), `ITER_NEXT_NATIVE` c2 (see "Native next bodies" below) | VmFoundation, VmIter |

No quickened forms for `GET_ITEM_K`, `SET_ITEM_K`, `BR_CMP_*`, arithmetic or truth tests: their
handlers have inline fast paths instead (exact list/tuple/str with an immediate int and exact dict
for `GET_ITEM_K`; an exact list with an in-range immediate int for `SET_ITEM_K`, the same leaf
store as `SET_ITEM_LIST_INT`). For an exact dict, both constant-key handlers cache an entry
index for an exact string. A shared shape or the dict's keys version pins the index, never
its address or value. Watchers, lazy imports and probes that would call Python equality
cannot train the cache. Stores keep the normal GC and lazy-import barriers. A constant
slice of an exact list goes straight to
`list::getitem`/`list::setitem`; immediate numbers, exact strings for `==`/`!=`, and membership in an exact
set, frozenset or dict have comparison fast paths; plain Python dunders run as frames
(`frame::enter_py_above`/`enter_cont`). `BUILD_SLICE` fuses with a following narrow
`GET_ITEM`/`SET_ITEM` keyed by its result on an exact list when that register is dead after
the subscript (`ops::data::temporary_dead_after`: not a named local; above a covering
handler's live top; on fall-through overwritten by the `GET_ITEM` itself, written without being
read by the next instruction, or above its live top; the code-only verdict is memoised in the
subscript's `ItemCache.aux`, 0 unknown, 1 dead, 2 live): one `list::get_slice`/`set_slice`
call, no slice object, errors raised at the subscript. Nothing installs a form whose handler has not landed
(a slice only installs its own forms; there is no registry).

**Computed dictionary keys (`dict::find_fast`, `dict::set_fast`).** Compact objects with the same nonzero
shape have the same ordered string names. The runtime caches an exact string's entry index
or its absence across those objects, not its value or the prototype's answer. Collection
invalidates the unrooted name identity; changing the keys changes or clears the shape.
An overwrite uses the cached index in the receiving object's own storage, preserving its key
and insertion order. The normal write barrier and lazy-import invalidation still apply.
Dictionaries with general keys retain their normal hash and equality protocol.
`StringSlots` uses the low 15 bits of `dict.shape` for a **present exact string's**
inline index, not for symbol identity, complete arity, or a template pointer. Adding
or deleting a JS symbol, or installing data attributes on that symbol, preserves
this index. Keys-version dependencies still invalidate on these changes. Arbitrary
Python keys cannot train a projection; watchers and lazy stores disable it.

A named JS store may cache an add-property transition on an exact compact receiver.
Its template proves the missing key; the hit checks the receiver's actual spare capacity,
and a guard pins absence on the default object prototype. A changed receiver layout,
descriptor, prototype setter or nonextensible receiver takes the ordinary assignment path.
The leaf declines a watched owner even for an immediate value: the template being installed
is itself a heap edge.

**Materialized JS named properties.** `PlainEntry` predicts an insertion-order
index across exact dictionaries. The `PLAIN_TABLE` certificate (objects.md),
a bounds check, and an exact-string key comparison on the *current table*
prove that the live slot is the requested data property. A different key order
falls back to probing; an absent result additionally guards the end of the
prototype chain. Neither an entry pointer nor a property value is cached.
A named-load site additionally remembers up to eight `(plain_layout, index)`
pairs for stable materialized string layouts; a reserved index means the name
is absent. Each layout is a proof about the receiver's **own strings only**:
an absence still checks the prototype guard and excludes JS builtin globals
before returning `undefined`. Computed string probes can reuse an index on the
same layout with the ordinary name/collection-epoch guards.

**Own data of native receivers.** A native receiver's own-property table (an error's, whose
hidden stack key makes it general and whose `message` attributes give it metadata) gets no
plain-table certificate, and its keys version belongs to one object. A named
`JS_GET_PROP` of a string own data entry there caches `Plan::NativeData` instead: the
class version, the entry index, and a `properties::DataProof` of its data attributes (no
metadata, or a metadata literal of one complete string layout, such as every fresh error's
`message` attributes, whose entry for the name, if any, is read on each hit). A hit
requires the entry at that index to hold the site's very name (identity:
`dict::identical_entry`), so it proves presence and never absence; `message`, virtual on an
error without the own property, is therefore cacheable here though no absence plan takes
it. The trace recorder emits the same check as the leaf helper `JS_NATIVE_DATA` after the
class guard (`access::native_own_data`).

**Own properties of described dicts.** An exact dict with a descriptor table
(`Object.defineProperty`, an accessor) has no keys version a cache could share across
receivers: with an accessor it has none at all (`dict::mark_accessor`). Its first string
descriptor starts that table as a shared one-key literal (`properties::describe`), so objects
given the same descriptors in the same order share its layout. A named `JS_GET_PROP` of such
a receiver's own string entry caches `Plan::DictData` (the entry index and a `DataProof`, as
`Plan::NativeData` without the class) or, for an accessor, `Plan::DictGetter`: the entry
index and a `properties::GetterProof`, the descriptor layout and the position of the key's
descriptor, read on each hit for its getter. The interpreter runs that getter as a frame
above when it is a JS function of `this` alone; the trace calls the leaf helpers
`JS_DICT_DATA` and `JS_DICT_GETTER` with the same packed index and proof.
A lazy data property (`properties::define_lazy`, flags `ACCESSOR | LAZY`) proves neither: no
`DataProof` holds for it and `GetterProof::getter`/`own_getter` decline it, so its first read
reaches `properties::own`, which stores the value in place; the key's descriptor then becomes
plain data attributes, which a `DataProof` accepts from then on.

**JS site fields (shared by all tiers).** After every training attempt a named JS site
(`JS_GET_PROP`, `JS_SET_PROP`, `JS_LOAD_METHOD`) mirrors its first PIC way in its own
`AttrCache` (`js_cache::mirror_first_way`), so a hit needs neither the plan buffer nor a
plan switch. At most one of `type_version` and `aux_version` is nonzero; a failed or
poisoned attempt clears all four fields.

| `type_version` | Site | Guard and meaning |
|---|---|---|
| `0` | any | No instance plan; `cached` is `NONE`. |
| nonzero | `JS_GET_PROP`, `JS_SET_PROP` | First way `Plan::Inline`: a receiver whose type has this version is an `Instance` with the name at inline value `index` (bounds, unset slot and, for a store, the barrier are still checked). |
| nonzero | `JS_LOAD_METHOD` | First way `Plan::Method`: for such a receiver the method is `cached`, staged with the receiver, when trailing field `index` (the `__dict__`) is unset; `index == u32::MAX` means the type has none to check. |

A `JS_LOAD_METHOD` site whose first way reads an own entry of an exact dict by string
layout or plain table mirrors it in `aux_version` and `index` exactly as a `JS_GET_PROP`
site does (below), with `type_addr` zero. One whose first way reads a dict guarded by its
keys version mirrors it with `type_version` zero: `aux_version` is that keys version,
`index` the holder kind and `type_addr` the address of the method's value slot
(`dict::value_slot`, valid while the keys version matches). Kind 0 is the receiver itself,
an exact dict (`Plan::Dict`); kinds 1 and 2 are `Array.prototype` for an exact array
without own properties and `String.prototype` for a string (`Plan::Prototype` without a
prior), whose dict is then `cached` (traced, as `type_version` is zero). A hit reads the
value after its guard matched and stages the callable as the PIC way would; a miss leaves
the PIC to the generic variant.

`cached` follows the rule of Python's method plans (§ "GC" below): `Code::trace` skips it
while `type_version` is nonzero, and it is read only after that version matched a live
receiver, whose type keeps the method alive. The two fields are written and cleared
together. A type version is never reused, so a mirror left on a site that later
de-specialised states nothing false; the interpreter reads it only in the quickened
handlers and re-writes it at the next training attempt. `form` and `poly` stay zero on JS
sites, and `type_addr` except for a method holder's slot: the trace recorder's Python
site-plan path (`form == LOAD_ATTR_DICT` and friends) must not see these mirrors. The
baseline tier takes instance plans from `js_cache::instance_hint` (the PIC), not from these
fields: an inline value, or a method of any callable kind the type version pins (a native
`Map.prototype.get` too), staged with the receiver after the shadow field (the native
expando slot of a `Map`/`Set`) reads unset. A `.length` load whose first way is
`Plan::ArrayLength`/`Plan::StringLength` (`js_cache::length_hint`) reads an exact array's
length, or a string's code-point count while its UTF-16 layout word is zero (no astral
code point), and leaves anything else to the stub. For a method load it compiles a
mirrored `Array.prototype`/`String.prototype` holder as constants
(`js_cache::prototype_method_hint`: the receiver kind, the prototype's
keys version, the slot, and the native method's type and definition, whose `js_receiver`
stages the receiver), and reads a mirrored string-layout or plain-table way at run time as
for a `JS_GET_PROP` site, after testing that `type_addr` is zero.

A site whose first way is mirrored by `type_version` and that sees other classes keeps
their ways in the PIC; the fast variants scan its at most `POLY_WAYS` plans for the
receiver's type version before leaving the instruction to the generic variant.

`aux_version` mirrors a dict way with `state.counter == SPECIALISED`: on a `JS_GET_PROP`
site as below, on a `JS_SET_PROP` site only the string-layout row (first way `Plan::Dict`
with a `StringSlots` guard: the store overwrites the entry at `index` when the barrier
would do nothing and the value is no lazy import). Here `aux_version` is **not** a
dictionary keys version (on a `JS_LOAD_METHOD` site with a nonzero `type_addr` it is,
above):

| `aux_version` | Guard required before reading `index` |
|---|---|
| `0` | No scalar plan; use the JS PIC. |
| `1..0x8000` (exclusive upper bound) | Exact dict with `shape.strings() == aux_version`; read the inline value at `index`. This includes a literal's symbol projection. |
| `0x8000` (`DictShape::PLAIN_TABLE`) | Exact dict with `shape.plain_table()`; check `index < entries_len` **and** the live key at that index against the site's rooted `name`, then read the materialized entry. There is no inline value offset. |

Only JS cache training writes those fields on these sites. Consumers must
not replace them with an independent baseline or trace plan. A miss leaves the
PIC available, including its other ways; poison and failures retire the shortcut.
At a specialized `JS_GET_ELEM` site, `ItemCache.aux == 1` means its only way is
an exact-array element load (nonnegative immediate index, in bounds and not a
hole). This is a separate site from a Python subscript or slice-fusion site.
A read of a computed string key an ordinary exact object lacks can instead train
`Plan::AbsentElement`, shared by changing keys and receiver layouts: a string projection,
plain-table certificate or metadata-free cacheable exact-string table proves that an own hit is
data, and own absence alone never returns `undefined`. A metadata-free nonglobal receiver and a
guarded terminal `Object.prototype`, probed for the current key, must exclude any inherited
behavior; the way then answers `undefined`, or the own entry the key has since gained. Stores
keep the generic writer, whose insertion costs no more than a cached one would; traces retain
their own dynamic key/prototype guards.
A specialized `JS_SET_ELEM` site keeps the same marks for its stores: `aux == 1` runs the
exact-array store (`js_cache::list_store`, which checks the array itself) without scanning the
PIC, and `aux == 3` stores into the only `Plan::Dict` way's guarded dict at the entry whose key
is the computed key itself (`dict::identical_index`, as `dict::get_identical` finds it), so
one site serves every interned name of an object literal's layout (`o[ks[i]] = v`); a key
found otherwise takes the ways.
A `Plan::StringIndex` way reads `text[i]` of a string without astral code points as the
shared one-character string (`string::char_at`), which exists for Latin-1 units only;
`ItemCache.aux == 2` marks a site whose only way it is, and `aux == 3` one whose only way
is a `Plan::Dict`, read without scanning the PIC. A
`Plan::Dict` way on a literal's string projection or a certified plain table first finds
a computed string key by identity (`dict::get_identical`: the trained entry, then every
entry of a dict of at most `dict::IDENTITY_SCAN`), which is all the fast variant does;
the generic variant then compares the trained entry's key and looks the string up
(`dict::get_str`).
`JS_BINOP` with `in` answers `key in object` for an exact dict without property metadata
and a string key in place (`js_cache::has_property`): an own key by identity, then (out of
line in the fast variant) the own lookup, which a literal's key filter skips for most absent
keys (`dict::shape_excludes`), and `Object.prototype`'s, kept in the interpreter's name cache
under that dict's keys version and the collection count (`ops::access::cached_name`,
`remember_name`). The global object and every other receiver take `has_property`. The
baseline tier reads these shortcuts as compile-time hints only (`string_index_hint`,
`literal_elem_hint`): its templates guard every receiver themselves
(docs/design/baseline-tier.md).
JS array element paths accept only canonical index names from `0` through
`4294967294` (numeric `-0` names `"0"`). Other numeric keys, including
negative integers, use ordinary string-property lookup and assignment.

**JS method loads (`JS_LOAD_METHOD_CACHED`, `ops::js_cache`).** A receiver whose JS lookup is
Python's (`js_runtime::uses_python_methods`: a plain heap object or tuple outside the dict,
proxy, promise, typed array/buffer, `BigInt`, generator, callable and class-prototype
protocols, all fixed by its type: async generators, collections, iterators, JS class
instances, Python objects) takes `js_load_method_slow`'s Python tail, which stages a method
descriptor found on the type, a native one included, as `(descriptor, receiver)` without a
bound method (`attrs::unbound_method`, shared with Python's `LOAD_METHOD` slow path); the
site caches the same `MethodPlan::Method` (`Plan::Method`, hit `attrs::method_hit`: type
version and instance-shadow check). Exact arrays, strings and dicts, and the receiver kinds
whose lookup starts at a fixed native prototype (`BuiltinReceiver`: any generator at
`Generator.prototype`, a number or big int at `Number.prototype`), cache a prototype hit
(`Plan::Prototype`, the hit re-checking the receiver's kind and the prototype's guard). A
prototype with descriptor metadata (non-enumerable methods, a `[[Prototype]]` override) is
guarded by its keys version, which an accessor poisons, for an own hit only; a miss through
it takes the slow path. An instance of a JS class extending `Array` caches a named read or
method load past its own properties (`Plan::ArrayMember`): the hit checks the class
version, which pins every prototype view of its class chain (`js_runtime::view_chain_member`),
and that the receiver has no own property storage or a plain one (no descriptor metadata,
hence no `[[Prototype]]` override) without the name; a member of the views is weak (the
version pins it), one past them is an `Array.prototype` (or `Object.prototype`) entry
guarded as `Plan::Prototype` guards it. `length`, elements, accessors and own properties
take the slow path.

**Native next bodies (`ITER_NEXT_NATIVE` c2).** Installed for an iterator whose next body is
native and that no type-check-only form covers: the sequence (bytes, bytearray, wide str,
`__getitem__` sequences), range (outside the immediate range), dict (keys, values, items) and
set iterator families, which cannot be subclassed, and instances of a type whose
`Type::iternext` is set. The owner of an immutable builtin type sets `iternext: fn(&mut Rt,
Value) -> PyResult<Option<Value>>` (`Ok(None)`: exhausted, nothing pending) on the exact type
only; it is never inherited, so a subclass (which may override `__next__`) misses. `builtins`
sets it for `enumerate`, `zip`, `map`, `filter` and `reversed`; `container::next_builtin`
uses it too, so native consumers (`sum(zip(..))`, `dict(enumerate(..))`) skip the `__next__`
call as well. The guard is the family or the hook's presence (no type guard cached at the
site); the handler runs in the generic variant (D8), using `container::next` when no leaf
or continuation applies: no slot lookup, no generic call dispatch, no `StopIteration` on
exhaustion (one raised by a source is caught as by the canonical form).

*Row fusion.* A native row writer (`Type::iternext_into`) can write a row directly to a matching
narrow `UNPACK R[a..a+n], R[item]` at the jump target (`n <= 8`), then continue after the
`UNPACK` without making a result tuple. The `UNPACK` must immediately consume this `ITER_NEXT`'s
A, and no new output may be written on a failed step.
`ops::iter_cached::unpack_item_dead` proves the tuple is unobservable: A is not a named local, the
`UNPACK`'s own exception handler cannot read it, and the `UNPACK` overwrites it or it is dead on
entry to the next instruction. `Code::live_sets` supplies exact register liveness when a live
top alone cannot prove it, covering instruction effects (including call and closure windows),
exception edges and generator resumes. The site caches only this code-only verdict; tracing
and monitoring still execute the `UNPACK` separately, and baseline and trace recording use
the same verdict.

Exact forward dict item iterators over exact dicts (including those made by `d.items()` views)
write two-target rows with no allocation or rooted buffer. They use the normal cursor and
remaining count, skipping deleted entries in insertion order. Size mismatches or extra keys
are left to the normal error path, and subclass dictionaries and unfused rows retain the
ordinary tuple-producing path.

The interpreter and baseline tier step exact `enumerate` and non-strict two- or three-way
`zip` rows with list/tuple iterators or immediate range iterators directly, without a
rooted buffer for a matching `UNPACK`. An unfused leaf row is rooted before materialising
the tuple. An `enumerate` count or range step that would leave the immediate range misses
before advancing any source; strict zips and other unsupported sources use the ordinary
native step. Zip steps sources in order (including repeated iterators) and stops at the
first exhausted one, keeping earlier advances and writing no targets.

**`LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` sites** (canonical, never quickened) use their
`AttrCache` for the immutable name and `index` as a ran-before flag (0 until the first execution,
then 1): the first execution with a `None` object takes CPython's generic path (codegen.md).
A `LOAD_SUPER_METHOD` with Python's lookup (no `SUPER_JS`) whose lookup paired the method
with the object also remembers it: `type_version` the version of the object's own type (a
subtype of the class, so no `__class__` stand-in decided the check), `aux_version` the
class's version, `cached` the method, held weakly like a load plan's (`Code::trace`); a
later execution staging the builtin `super`, a class of that version and an object (no
class) whose type has that version reuses it without the lookup. Nothing else reads or writes
these records; `--no-quicken` does not change the flag or the remembered method.

**Canonical `ITER_NEXT` and Python `__next__`.** Once a site is `DISABLED` (always under
`--no-quicken`), the canonical body first offers the iterator to `dunder::start_next`, which runs a
plain Python `__next__` as a `CONT_NEXT` frame of the current driver; sites that may still
specialise take the slow path, so the statistics are unchanged.

**Polymorphic loads (`LOAD_ATTR_POLY`, `LOAD_METHOD_POLY`, ADR 0018), the one exception to
"monomorphic only".** `LOAD_ATTR` with instance plans (`LOAD_ATTR_SLOT`, `LOAD_ATTR_DICT`,
`LOAD_ATTR_NAMESPACE`, `LOAD_ATTR_CLASS` with `aux_version == 0`), and `LOAD_METHOD` with
`LOAD_METHOD_FUNC` plans (entry `cached` = the function, `index` = the NoDict field; the hit
writes the function to A and the receiver to A+2, so the paired `CALL_METHOD` forms see the
monomorphic window). Entries of one site are all of one family. A site goes polymorphic when it re-specialises (after `MISS_LIMIT`
misses, `respecs >= 1`) for a receiver *type* (`type_addr`) other than the one its last
monomorphic plan (`form`, `type_version`, `index`, `aux_version`, `cached`) recorded (the same type
with a new version re-specialises monomorphically): that plan and the new one
become the first two entries of a lazily allocated `PolyAttr` (one `buffer_alloc`, released with
the code; entries' `cached` weak like the site's). A polymorphic site that re-specialises again
replaces the entry for the same type, appends while fewer than `POLY_WAYS` are in use,
or restarts from the new entry alone when full; every install counts against `MAX_RESPECS`, so a
megamorphic site ends `DISABLED` as before. The hit: one type-version read, a linear scan of at
most four entries comparing `type_version`, then that entry's monomorphic hit check (the same
helpers as the monomorphic forms); a miss is a normal `miss` + canonical `LOAD_ATTR`. Under
`--deopt-stress` a poisoned install writes `POISON` into the entry it added; under
`--no-quicken` nothing is installed. Statistics count both polymorphic forms as `attr` forms like
any other (`hits` = its executions − misses), so the hit rate keeps its meaning.

**Call forms (`crate::ops::calls`).** Specialisation runs after the canonical call succeeded
(its frame pushed or its native result written) and only reads (`plan_call`, `plan_keywords`).
Every plan has a `version` the hit compares, so `--deopt-stress` poisons `version` alone.
- *Python plans* (`CALL_PY_EXACT`, `CALL_METHOD_PY_EXACT`): `aux` = window (`Plain` 0,
  `SelfArg` 1, `NoSelf` 2) in bits 0–7 | `PY_BOUND` (bit 8) | `PY_CALLABLE` (bit 9) | the
  number of trailing defaults to fill from bit 16; `cached` = the exact function, `version` =
  its `Function.version`. Requires plain positional parameters (`fast_arity`, or
  `receiver_arity` when the receiver leads the values: a `SelfArg` window, `PY_BOUND`,
  `PY_CALLABLE`; it also admits `JavaScript` code whose slot 0 is `this`) and, for a short
  call, a `__defaults__` tuple covering every missing parameter, except for `JavaScript` code,
  whose missing parameters are `undefined` (its default parameters are compiled into the body,
  `call::bind_js_params`): a short call to it fills `undefined` instead. The hit, after the
  window check of the method form:
  1. any exact Python function whose fast arity (receiver arity for a `SelfArg` window)
     equals the window's count (the canonical inline condition), unless `version` is
     `POISON`: no identity guard, so a callee that
     varies per receiver type (`LOAD_METHOD_POLY`) keeps hitting;
  2. the cached function by identity and version, filling the `fill` last items of its
     defaults tuple (`undefined` for `JavaScript` code) after the arguments;
  3. `PY_BOUND`: an exact `method` whose `__func__` is the cached function (`f = obj.m;
     f(x)`, any receiver); `PY_CALLABLE`: a non-type instance whose type's version is
     `class_version` (the type's `__call__` slot held the cached function); both with the
     function's version. The receiver becomes the first argument: shifted in at `B` (plain
     window, memmove) or written into the free `NO_SELF` slot (method window).
  The frame push (`enter_exact`) checks that the words it writes beyond the caller's window
  fit the stack and counts the depth (`RecursionError` at the call otherwise, nothing
  written), then writes the header with `FrameRet::new_unchecked`/`CallerBase::new_unchecked`/
  `FrameInfo::new_unchecked` (abi.md): no binder and no panic path; the callee's `ENTER`
  checks and clears the rest of its frame.
- *`CALL_KW_PY_EXACT`*: `cached` = the exact function, `version` its version, `aux` = the
  keyword count `k` (≤ 8), `perm[i]` = the parameter slot of keyword `i`. Planned only when the
  function has plain positional parameters (≤ 64), every keyword (the site's immutable
  `kwnames`) names a distinct parameter that is not positional-only and not filled
  positionally, and every parameter left over has a default; anything else (keyword-only
  parameters, `*args`, `**kwargs`, unknown or duplicate names) stays `CALL_KW`, whose binder
  raises CPython's messages. The hit copies the `k` values aside, writes the defaults from the
  first keyword position on, then each value into `perm[i]`.
- *`CALL_BUILTIN_TYPE`*: `cached` = the class, `version` = its metatype's version,
  `class_version` = its version, `construct` = `typeops::direct_construct(rt, class)` (the
  whole positional `type.__call__` of a class whose `__new__`/`__init__` are native defs;
  objects-api.md), or `None` for `type(x)` with one argument, answered inline. The intrinsic
  JS `String` class (`js_runtime::builtin_string_conversion`) takes
  `js_runtime::string_conversion` instead: `String(x)` gives a primitive string, never an
  instance, so the conversion is the whole call. The hit calls
  `construct(rt, class, window)` through `slow!`; any class or metaclass change (an
  `__init__` assigned later) changes a version and misses.
- `CALL_NATIVE` keeps builtin functions (identity; `descr::call_def` with one arity check,
  `descr::call_native` for CPython's errors) and the `CONT_INIT`/generic class plans for classes
  `direct_construct` refuses. Every such hit calls out, so the fast variant bails at once,
  except a one-argument call of a def tagged `Intrinsic::Len` / `Intrinsic::Ord` (`aux`
  `NATIVE_LEN` / `NATIVE_ORD`, CPython's `CALL_LEN`): its fast variant answers `len` of an
  exact str, list, tuple or dict and `ord` of an exact one-character str inline, a leaf;
  any other argument runs the body. Two kinds resume an exact generator that is `Created` or
  `Suspended` in the caller's driver (`generator::resume_from_call`, a `GEN` frame with
  `INFO_CALL_RESUMER`: a yield writes A and falls through, a return raises `StopIteration` at
  the call) unless tracing or monitoring is active: `NATIVE_NEXT`, a one-argument call of the
  def tagged `Intrinsic::Next` (`next(g)`), and `NATIVE_GENERATOR_NEXT`, a call without
  arguments of a `method-wrapper` whose `__func__` is the slot wrapper tagged
  `Intrinsic::GeneratorNext` (`step = g.__next__; step()`). The second caches the slot wrapper
  (long-lived, in `generator`'s namespace), never the per-generator callee: the hit compares the
  bound method's `__func__` with it and reads the generator from `__self__` (a bound method
  never changes either). A callee that fits but cannot be resumed here (running, finished,
  another receiver, tracing) takes the generic call, which raises as the native body does,
  without counting a miss. A call of the JS control helper (the def tagged
  `Intrinsic::JsControl`, `aux` `NATIVE_JS_CONTROL`) answers `BindStart` of an array a pattern
  indexes directly (an exact list with header `aux` 0, long enough, while
  `Array.prototype[Symbol.iterator]` is the builtin `values`) with the array, and
  `ArrayIntact` with that last check, inline (`js_runtime::control_quick`, a leaf, in both
  variants); every other operation calls the helper. A call of the JS `catch` helper (the
  def tagged `Intrinsic::JsUnwrapExc`, `aux` `NATIVE_JS_UNWRAP`) passes an exception whose
  type version `js_caught_types` holds through inline (`js_runtime::unwrap_quick`, in the
  fast variant and in `native_cached`, which the baseline tier calls); every other value
  calls the helper.
- `CALL_METHOD_NATIVE` with the `GENERATOR_STEP` flag (`g.__next__()`, the slot wrapper
  tagged `Intrinsic::GeneratorNext` with no argument, or `g.send(x)`, the def tagged
  `Intrinsic::GeneratorSend` with one): under the plan's guards, an exact generator of
  Python code that is `Suspended`, or `Created` and sent nothing or `None`, is resumed in the
  caller's driver with the argument (else `None`) sent, as `NATIVE_NEXT` resumes it
  (`generator::resume_from_call`), unless tracing or monitoring is active. Any other
  receiver state takes the native body in the generic variant, which raises as it does.
- `CALL_METHOD_NATIVE` with the `LIST_APPEND` flag (`list.append(x)`): an exact, unwatched
  list with spare capacity appends inline (`list::append_unwatched`, a leaf); a full or
  watched list grows through `list::append` in the generic variant, without the descriptor's
  entry decoding. Other descriptors bail at once (their hits call the body).
- `CALL_METHOD_LEAF` (fb): a `CALL_METHOD_NATIVE` plan whose `aux` leaf field (bits 19-24) names
  a leaf that calls nothing: `list.append` into spare capacity, `Map` get/set/has/delete and
  `Set` add/has/delete on a key that needs no conversion (an insert fills spare capacity and
  needs no larger index, a removal does not compact), array `push`/`pop`
  and `charCodeAt` on one-byte text. Its fast variant is that leaf alone and keeps no frame; a
  decline or guard miss bails to the `CALL_METHOD_NATIVE` fast handler on the same site (the
  generic variant elsewhere). Scanning leaves (`shift`, `includes`, `indexOf`, string searches)
  stay `CALL_METHOD_NATIVE` hits (`js_runtime::MethodLeaf::run`). A `NO_SELF` plan (`aux`
  exactly `AUX_NO_SELF`) of `Math.floor`, `ceil`, `round`, `trunc`, `abs`, `sqrt` with one
  argument or `Math.min`/`max` with two is a `CALL_METHOD_LEAF` too: `perm[1]` names its
  `js_runtime::MathLeaf`, guarded by the callee's identity and the validity word, and
  answered in place for number arguments; any other argument bails to the native body.
  The baseline tier runs the same leaf through `method_leaf_site` (no frame published);
  its decline calls the native body as `CALL_METHOD_NATIVE` does. Array `push`/`pop`,
  `charCodeAt` and the `Math` leaves it emits as machine code first (`ops::compiled_method_leaf`
  picks them; the code guards the `aux` word and, for `Math`, the `perm[1]` byte at
  `MATH_LEAF_OFFSET`), with the Rust leaf's exact answers; what that code leaves out (a
  sorting list, a prefix-buffer string, an int `Math.abs(-2^46)`, a non-number argument;
  on x86-64 without SSE4.1 the rounding functions) goes to `method_leaf_site`.
- `CALL_METHOD_NATIVE` with the `ASYNC_NEXT` flag (a JS async generator's `next(v?)`, ADR
  0196), in the generic variant: on an idle wrapper (no request pending, not started or
  suspended at a `yield`) and with no recording, tracing or monitoring active, the request's
  promise is made and the raw generator's frame pushed in the caller's driver with
  `INFO_JS_ASYNC_RESUMER`; when the frame leaves (a yield, an `await` or `for await` step, a
  return or an exception) the request completes as the native `next` would and the call gives
  the promise. Anything else runs the body. The baseline tier leaves such a site to the
  interpreter.

## 4. The protocol (`crate::quicken`)

`SiteState::counter`: `0..=` a back-off count of canonical executions until the next attempt
(records start at `COLD = 2`: the third execution attempts, so one-shot code never specialises;
`DISABLED` from the start under `--no-quicken`); `SPECIALISED = 0xFFFE` while the byte is
quickened; `DISABLED = 0xFFFF` forever generic. `misses`: guard misses while specialised, failed
attempts while generic. `respecs`: specialisations so far.

```rust
pub const COLD: u16 = 2; pub const SPECIALISED: u16; pub const DISABLED: u16;
pub const POISON: u32 = u32::MAX;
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

A `JS_GET_PROP_CACHED` on an ordinary JS class can call a fixed-arity JS getter in the
current driver. The receiver type version pins the `property`, not its getter: Python can
reinitialize the descriptor in place. The interpreter reloads `fget` and the tracing JIT
guards it before inlining. Reparented prototypes and instance descriptor overrides use
ordinary JS lookup.

`JS_GET_PROP` and `JS_LOAD_METHOD` cache own constructor data held in a namespace or
static value table under the class version. A wrapped callable is read afresh; an accessor
or a descriptor requiring binding takes ordinary lookup. Changing/deleting a static or
moving it aside for a prototype member invalidates the version first.

Computed loads and overwrites of an existing inline symbol pair guard the receiver version,
the pair's extent and the live key's identity. The cache holds the position, never the
symbol: different instances can reuse that position, and materializing an accessor retires it.

A computed store that adds a new symbol pair to a plain JS class instance (`AddSymbol`)
holds the symbol strongly and guards the class version, which pins the class's symbol mask
(growing it invalidates the version first) and a descriptor-free MRO for that key; the
receiver must still be inline with the recorded inline count and lack the key among its own
pairs. The first instance of a class still grows the mask through the slow path.

A computed load of an ordinary symbol on an exact plain dict (`DictSymbol`) holds the symbol
strongly and probes the live receiver's own table (`js_runtime::plain_symbol_own`) instead of
recording an entry position, so receivers of any shape share one way. The receiver must have
no descriptor metadata, a projected literal layout, or a certified plain table (only symbol
data flags, no `[[Prototype]]` override); the global object and any probe that would need
Python equality decline. An own miss reads `undefined` only while `Object.prototype`'s keys
guard still proves the key absent. The generic variant may certify a plain table on the way.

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
  `cache-stats kind=<attr|global|call|item|iter|js-binop> specialised=N failed=N hits=N misses=N
  despecialised=N disabled=N hit_rate=R` (decimal integers; `hits` = executions of the kind's
  quickened forms − `misses`; `R` a percentage with one decimal, or `-`), then one line per
  opcode byte the counting driver executed, in byte order: `cache-stats op=NAME executions=N`
  (a wide instruction counts its prefix and its core opcode; baseline and trace code count
  nothing). Tests read the same
  counters: `vm.cache_stats() -> Option<&quicken::CacheStats>`, `stats.kinds[SiteKind::K as
  usize]` (`specialised failed misses despecialised disabled`),
  `stats.quickened_executions(SiteKind::K)`.
- **Plan statistics (debug builds only, `vm::quicken::plans`)**: under `--cache-stats` a debug
  build follows the kind lines with process-wide `plan-stats` lines (release builds compile the
  counters to nothing): `plan-stats op=NAME installed=N executed=N misses=N failed=N
  disabled=N` per opcode with counters (a quickened form's installs, executions and misses; a
  canonical opcode's failed and given-up attempts), then `plan-stats op=NAME variant=LABEL
  installed=N taken=N` per plan variant: the fast path a plan selects inside its form (call
  plans: `exact`, `defaults`, `bound`, `callable`, `generator`, `keywords`, `keywords_bound`,
  `len`, `ord`, `next`, `isinstance`, `class_py_init`, `class_allocate_only`, `list_append`,
  `list_append_grow`, `native_direct`/`native_generic`, `construct`, `type_of`; `ITER_NEXT_NATIVE`
  `dict_leaf`, `dict_items_leaf`, `row_leaf`, `row_into`, `next`; `LOAD_ATTR_GETSET` `bound_method`). A plan
  installed but never taken, or a variant never installed on a workload that should use it, is
  the audit's signal. The harness ignores these lines (their prefix is not `cache-stats `).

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
- **GC**: records are traced by their `Code` (`name`, `kwnames`, and `cached`/`init` of plans
  not guarded by a version); a collection keeps caches; guards make stale entries harmless.
  A plan guarded by a type version (attribute sites, `PolyEntry`), a class version (class
  call plans) or a function version (Python-function call plans; `CallCache::weak` marks the
  weak call plans) holds its objects weakly, as CPython's specialisations keep only versions:
  versions are never reused, so a dead class's plan never matches, and while the version
  matches the live type keeps the cached object alive. Every reader (interpreter and JIT
  recorder) dereferences `cached`/`init` only after its guard matched the live receiver.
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

`keys_version` uses the runtime's **same allocator as type versions**, but lazily. The field
holds 0 after any key or storage change (and in a new dict), `u32::MAX` while the dict is
uncacheable (watched, or a lazy-import value stored since its last key change), or the version
a cache was last given. Install sites call `dict::keys_version(rt, dict) -> u32`, which assigns
a fresh version when the field is 0 and returns 0 for an uncacheable dict or an exhausted
counter; hit paths compare their recorded nonzero version with the field directly (0 and
`u32::MAX` never match). Nonzero tags are never reused across dictionaries or types within
that runtime. Key insertion, deletion (`del`, `pop`, `popitem`, conditional or cached-hash
deletion), rebuild (resize, compaction, layout conversion), and storage-replacing `clear` drop
the version. Merges/updates adding keys use those paths; copy/empty-target-merge replaces
storage and never copies the source's version. Existing-value replacement keeps the key
version. A clear of a genuinely empty, allocation-free dict is a no-op and keeps its version.
Code that must notice key changes across Python calls without caching takes
`dict::keys_snapshot` and checks `dict::keys_unchanged`.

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
