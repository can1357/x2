# 03 — Tables, dictionaries, sequences, attributes, and metamethod dispatch

## 1. TL;DR

Ranked recommendations; wins are hypotheses, not measured Python speedups.

1. **Intern bytecode names and cache string hashes → remove hashing/content comparison from repeated name lookup → low complexity**, provided non-interned equal strings still work. LuaJIT's current table placement uses an interned string **ID**, not its content hash (`lj_tab.h:41-43`; `lj_str.c:282-295`).
2. **Version-guarded attribute plans with direct value-slot loads → eliminate repeated MRO walks, descriptor classification, and dictionary probes → medium/high complexity**, principally correct invalidation. Borrow the spirit of `nomm`, not its eight-bit implementation (`lj_meta.h:19-22`; `lj_obj.h:557-574`).
3. **Separate contiguous lists/tuples from dictionaries → one bounds check and indexed load, constant-time length → low complexity**. Borrow the array path, not Lua's mixed table or boundary-search length (`vm_arm64.dasc:3179-3212,3261-3286`; `lj_tab.c:652-670`).
4. **Ordered compact dictionaries with small indices and append-ordered entries → compact traversal and required insertion order → medium complexity**. Do not copy LuaJIT's scatter table wholesale: its physical-node iteration does not preserve insertion order (`lj_tab.c:591-614`).
5. **Shared attribute keys, inline values, lazy real `__dict__` → avoid one hash table per ordinary instance and often avoid a dictionary allocation → medium/high complexity**. CPython's 3.11 managed values and 3.13 physically inline values are distinct precedents, not the same layout ([C3], [C4]).
6. **Inline first dictionary probe in specialized handlers; cold generic probe helper → fewer calls and less dispatch overhead → medium complexity/code-size risk**. LuaJIT performs the whole interned-key chain in assembly (`vm_x64.dasc:3915-3952`; `vm_arm64.dasc:3213-3260`).
7. **Cache module/builtin entry indices guarded by namespace identity and key-layout epoch → repeated globals become guards plus a value load → medium complexity**. LuaJIT simply shares the string-table lookup path with globals (`vm_arm64.dasc:3161-3177`); Python needs two namespaces ([C6]).
8. **Container-level backward barrier and batched initialization → amortize marking work over many stores → collector-dependent complexity**. LuaJIT greys a black table and queues it once without testing each stored value's whiteness (`vm_arm64.dasc:345-351,3504-3547`).
9. **Literal size hints and immutable-key templates → avoid repeated resizing/hashing → low/medium complexity**. Preserve Python evaluation order, duplicate-key rules, and allocation identity; do not execute user equality/hash code during compilation (`lj_parse.c:1858-1956`; `lj_tab.c:168-210`).

**Recommendation:** interpreter-first ordered dicts, contiguous sequences, shared-key attributes, and small monomorphic inline caches. Retain JIT-compatible entry/layout identities, but no trace recorder, `HREFK`, or hotcount requirement in the table design.

## 2. How LuaJIT does it

All unqualified source citations in this report are relative to `LuaJIT-2.1/src/` in the supplied checkout. Host-layout sizes below are derived from the cited declarations, not measured with a C layout probe.

### 2.1 Two storage domains inside one object

The actual declaration is (`lj_obj.h:488-513`):

```c
typedef struct Node {
  TValue val;                 /* Must be first. */
  TValue key;
  MRef next;
#if !LJ_GC64
  MRef freetop;               /* Used only in node[0]. */
#endif
} Node;
typedef struct GCtab {
  GCHeader;
  uint8_t nomm;
  int8_t colo;
  MRef array;
  GCRef gclist;
  GCRef metatable;
  MRef node;
  uint32_t asize;
  uint32_t hmask;
#if LJ_GC64
  MRef freetop;
#endif
} GCtab;
```

`TValue` is an eight-byte union and GC64 references are eight bytes (`lj_obj.h:27-63,174-215`). Consequently the GC64 `Node` occupies 24 bytes: value at 0, key at 8, next at 16. The derived GC64 `GCtab` layout is 64 bytes: nextgc 0, marked 8, gct 9, nomm 10, colo 11, padding through 15, array 16, gclist 24, metatable 32, node 40, asize 48, hmask 52, freetop 56 (`lj_obj.h:63,488-513`).

The first 64 bytes can therefore hold the entire table header on a hypothetical 64-byte cache-line machine; this is a layout observation, not a guarantee of allocation alignment or the host's cache-line size. The value-first node permits a `Node *` to serve directly as a `TValue *` without an address adjustment; the VM explicitly relies on it (`lj_obj.h:497`; `vm_x64.dasc:4074-4088`).

Array slots cover **zero through `asize-1`**, not Lua's conventional one-based sequence indices. An unsigned comparison implements the array membership test, rejecting negative signed keys at the same time (`lj_tab.h:78-84`). The creator's internal API takes a non-inclusive array size and hash **bits**, not requested hash entries; the public-API adapter adds the otherwise-wasted zero slot (`lj_tab.c:129-154`).

Small arrays can follow the header in one allocation. `colo` records their original colocated size; growing them allocates a separate array and makes `colo` negative so eventual freeing still accounts for the original allocation (`lj_tab.c:81-123,227-237,248-269`). The limit is 16 elements in this checkout (`lj_def.h:62`). This trades one less allocation and initial locality against later copying; it does not make array pointers permanently stable.

Empty hash parts point to the state's nil node, with `hmask == 0`, instead of allocating buckets (`lj_tab.c:91-98,110-117`). A real hash allocation contains `1 << hbits` nodes and stores the corresponding mask and free-node cursor (`lj_tab.c:37-49`). This makes index reduction a bitwise AND, and makes empty-table creation cheap.

### 2.2 Hashing: an important correction to the usual summary

Current string table lookup uses:

```c
#define hashstr(t, s) hashmask(t, (s)->sid)
/* hashmask returns &node[hash & t->hmask]. */
```

The cached string content hash and intern ID are **different fields**, `GCstr.hash` and `GCstr.sid` (`lj_obj.h:303-313`; `lj_tab.h:35-43`). String allocation saves the content hash but assigns `sid` using an incrementing counter, periodically reseeded counter, or PRNG according to the security setting (`lj_str.c:265-295`). Thus “precomputed string hash in the interpreter” is directionally right about avoiding byte scans, but technically it is a preassigned string distribution ID in this revision.

Interning makes pointer equality sufficient for string-key identity: `lj_tab_getstr` checks string tag plus `strV(&n->key) == key`, then follows `next` (`lj_tab.c:391-400`). There is no per-probe byte comparison. The arm64 VM compares the entire tagged pointer after loading the node's value and key together (`vm_arm64.dasc:3230-3241`).

Numbers and pointer-like keys instead use `hashrot`, built from XOR, subtract, and rotate. There are separate two-operand-friendly x86 and other-target forms, with constants 14, 5, and 13 (`lj_tab.h:11-32`). Numeric hashing shifts the high word left once, making the sign bit irrelevant to the hash and keeping equal positive/negative zero compatible; general insertion canonicalizes negative zero (`lj_tab.h:45-52`; `lj_tab.c:514-516`). Booleans use their boolean value, and other collectable keys use the object reference (`lj_tab.c:20-32`).

These are inexpensive mixers for Lua's equality domain, not a proposed Python numeric hash. Python's equal cross-numeric keys require compatible hashes; arbitrary precision and user `__hash__` cannot be replaced with address hashing.

### 2.3 Chained scatter with Brent's variation

The hash area is one node array containing both anchor nodes and collision nodes, rather than separately allocated linked nodes. `hashkey` computes each key's main/anchor position (`lj_tab.c:20-32`); lookups start there and follow `next` (`lj_tab.c:391-433`).

Insertion scans `freetop` downward until it finds a node whose **key** is nil. On exhaustion it rehashes and retries (`lj_tab.c:439-455`). The cursor amortizes the search for unused space, avoiding repeated scans from the end.

When an occupied anchor contains a key whose own main position is elsewhere, insertion finds that chain's predecessor, moves the displaced node into the free slot, relinks its predecessor, and frees the desired main position. If the colliding node is already in its own main position, insertion links the free slot into the chain (`lj_tab.c:457-512`). This is Brent's variation: keep more keys at their main positions instead of needlessly lengthening all affected lookup chains.

The implementation also repairs chains around pseudo-resurrected string keys; this is not just a three-line textbook collision algorithm (`lj_tab.c:468-505`). Copying it into Rust would inherit nontrivial interaction with dead keys and GC lifetime.

Why it can be fast:

- A hit in the main position needs only a masked index, one node address, a key compare, and a value load (`vm_x64.dasc:3922-3937`).
- No allocator or separate node allocation is involved for a collision until the array runs out (`lj_tab.c:439-455,507-512`).
- Value and key are adjacent, enabling arm64 `ldp`; `next` can be issued before knowing whether the current comparison misses (`vm_arm64.dasc:3233-3241`).
- Collision misses still have a serial pointer-load dependency. Scatter placement does not magically eliminate random memory access (`lj_tab.c:391-399`).

LuaJIT table iteration scans array slots and then physical hash-node slots, skipping nil values (`lj_tab.c:591-614`). Moving nodes during insertion/resize is therefore compatible with its traversal implementation, but incompatible with Python insertion-order dict iteration unless another order structure is added.

### 2.4 Rehashing jointly chooses dense and sparse storage

`countint` bins nonnegative integer-valued numeric keys by their magnitude; `countarray` and `counthash` aggregate existing contents (`lj_tab.c:304-342`). `bestasize` chooses a dense range when its populated prefix is more than half full, and returns how many entries that array absorbs (`lj_tab.c:344-355`). `rehashtab` includes the prospective insertion, subtracts the chosen array population from the total, and sizes the remaining hash part (`lj_tab.c:357-369`).

Resizing can move integer entries between the two domains. It grows and clears the array, creates a fresh hash area, reinserts array entries displaced by a shrink, then reinserts live old hash values (`lj_tab.c:241-302`). This pays a scan on rare resize to optimize subsequent accesses and space use.

Python lists know exactly which indices exist, and Python dicts must retain insertion order even for dense integer keys. Therefore this clever combined sizing policy is mostly a **do-not-copy** for our initial containers. Borrow independent capacity hints and amortized resizing instead.

### 2.5 Literal templates and bulk stores

The parser initially emits `TNEW`, counts array/hash fields, and can replace that instruction with `TDUP` plus a constant template table. Constant keys and values enter the template; dynamic string-key fields can reserve a key with a marker to be filled at runtime (`lj_parse.c:1858-1919`). It packs array-size and hash-bit hints into `TNEW` and converts a final multires call field to `TSETM` (`lj_parse.c:1924-1956`).

`lj_tab_dup` allocates matching sizes, copies array slots, copies nodes, and relocates intra-array `next` links by the allocation delta. A table-valued template marker becomes nil; `nomm` starts cleared because the template may contain metamethod-name keys (`lj_tab.c:168-210`). For arrays below 64 slots this source selects an inline copy loop rather than `memcpy` (`lj_tab.c:177-186`). That threshold is a source choice, not a threshold we measured for Apple Silicon or Rust.

`TSETM` checks/grows the array once and copies a contiguous run of returned values; it does not perform one general lookup per element (`vm_x64.dasc:4206-4265`; `vm_arm64.dasc:3504-3547`). Its barrier is amortized over the run. Python list displays, exact-list `extend`, and known-size tuple construction offer analogous bulk initialization, but Python has no Lua multires expression semantics.

### 2.6 Metamethod negative caching and cold continuations

Metamethod names are interned once into GC roots by `lj_meta_init` (`lj_meta.c:33-48`). The first six metamethod IDs, `index`, `newindex`, `gc`, `mode`, `eq`, and `len`, fit in the byte-sized `nomm` negative cache (`lj_obj.h:557-574`). New empty tables start with all negative bits set; duplicates do not (`lj_tab.c:87-88,103-106,175`).

`lj_meta_fast` first tests no-metatable and then a cached-absent bit. Only an unknown result calls `lj_meta_cache`, which performs the string lookup and sets the bit when the value is absent/nil (`lj_meta.h:19-22`; `lj_meta.c:51-61`). One byte test replaces repeated hash probes on the common missing-hook path.

Mutating possible metamethod fields clears the negative cache. The generic setter clears it conservatively for every key, and the string store VM path clears it before probing (`lj_tab.c:550-554`; `vm_arm64.dasc:3369-3375`). Integer array stores need not clear bits for string-named hooks (`vm_arm64.dasc:3304-3345`).

On read miss, `lj_meta_tget` follows table-valued `__index` chains, or arranges a function call using a continuation. On write to an absent/nil slot, `lj_meta_tset` similarly follows `__newindex`, whereas writing an existing non-nil field goes straight to storage (`lj_meta.c:137-208`). Both cap the chain at `LJ_MAX_IDXCHAIN`, which is 100 here (`lj_def.h:71`). `mmcall` lays out the continuation and operands for the assembler VM instead of recursively running arbitrary Lua from the C helper (`lj_meta.c:106-133`).

Python borrowing opportunity: cache absence and cache a resolved plan. Python incompatibility: a data descriptor can override even an **existing** instance field, so “non-nil old slot means direct store” is not a valid attribute rule.

### 2.7 Interpreter handlers, instruction costs, and barrier order

The x64 constant-string read starts with (`vm_x64.dasc:3921-3932`):

```asm
mov TMPRd, TAB:RB->hmask
and TMPRd, STR:RC->sid
imul TMPRd, #NODE
add NODE:TMPR, TAB:RB->node
settp ITYPE, STR:RC, LJ_TSTR
1:
cmp NODE:TMPR->key, ITYPE
jne >4
mov ITYPE, NODE:TMPR->val
```

The corresponding arm64 core is (`vm_arm64.dasc:3223-3241`):

```asm
ldr TMP1w, TAB:CARG2->hmask
ldr TMP2w, STR:RC->sid
ldr NODE:CARG3, TAB:CARG2->node
and TMP1w, TMP1w, TMP2w
add TMP1, TMP1, TMP1, lsl #1
add NODE:CARG3, NODE:CARG3, TMP1, lsl #3
// Tagged key constructed in CARG4.
1:
ldp TMP0, CARG1, NODE:CARG3->val
ldr NODE:CARG3, NODE:CARG3->next
cmp CARG1, CARG4
bne >4
```

The multiply by 24 becomes multiply-by-three plus scaled add. Independent header, string-ID, and node-pointer loads overlap; collisions serialize on the chain pointer. A hit checks nil before returning, because a nil-valued node still requires the missing-field/metamethod decision (`vm_arm64.dasc:3241-3258`).

`TGETV` distinguishes integer versus string keys, uses direct array lookup when in range, and sends other keys to generic helpers. `TGETB` embeds the byte index, removing a key-slot load/type test. Both check `__index` only on nil (`vm_x64.dasc:3872-3914,3953-3976`; `vm_arm64.dasc:3179-3212,3261-3286`).

`TSETV`/`TSETB` use the same direct-array addressing, inspect the old slot for `__newindex`, and perform the barrier. `TSETS` probes strings inline, can call `lj_tab_newkey` on miss, and clears `nomm` (`vm_x64.dasc:4000-4168`; `vm_arm64.dasc:3304-3448`). This separates extremely common overwrite/read operations from allocation, rehash, and user-code entry.

The backward barrier clears BLACK, pushes the table onto `grayagain`, and links through `gclist` (`vm_x64.dasc:377-383`; `vm_arm64.dasc:344-351`). VM stores skip a value-is-white check, accepting occasional unnecessary re-greying to keep the store path short (`vm_x64.dasc:4047-4050,4127-4130`; `vm_arm64.dasc:3335-3338,3414-3419`). Clearing BLACK makes later stores avoid another queue insertion until the object becomes black again.

There is an architecture-specific ordering detail: x64 performs the black check/barrier before the value store; arm64's common array path stores first, then tests the loaded mark byte (`vm_x64.dasc:4023-4030`; `vm_arm64.dasc:3320-3328`). These are not permission to use either order under arbitrary concurrent collection. The non-calling critical region and collector invariant must be specified together.

On arm64, new-key insertion handles the needed barrier and the VM writes the value without a second barrier; x64 retries its value barrier path (`vm_arm64.dasc:3404-3415`; `vm_x64.dasc:4116-4125`). Preserve the invariant, not identical instruction placement.

### 2.8 Globals and the limited JIT hook

`GGET`/`GSET` load the current function's environment and branch into `TGETS`/`TSETS`, sharing the whole probe implementation (`vm_x64.dasc:3854-3870`; `vm_arm64.dasc:3161-3177`). There is no Python module-plus-builtins fallback in that sequence.

For constant-key traced accesses, the recorder can remember a concrete node slot, guard `hmask`, load the node base, and emit `HREFK`; ordinary cases emit `HREF` (`lj_record.c:1483-1511`). The arm64 backend checks the key at the predicted slot and exits on mismatch (`lj_asm_arm64.h:913-947`). This is a **JIT hook**, not what the interpreter's `TGETS` does. Our analogous future hook is a guarded entry index, never a permanently retained interior pointer.

### 2.9 Observed bytecode

Executed from the supplied `src/`, without modifying source files:

```sh
./luajit -bl -e 'local function f(k,v,g) local t={x=1,y=2,10,20}; t.x=v; t[k]=v; t[3]=v; local a,b,c=t.x,t[k],t[3]; local u={g()}; sink=t; return a,b,c,u end; return f'
```

Relevant observed output, omitting function addresses and final return moves:

```text
0001    TDUP     3   0
0002    TSETS    1   3   1  ; "x"
0003    TSETV    1   3   0
0004    TSETB    1   3   3
0005    TGETS    4   3   1  ; "x"
0006    TGETV    5   3   0
0007    TGETB    6   3   3
0008    TNEW     7   3
0009    MOV      8   2
0010    CALL     8   0   1
0011    TSETM    8   0      ; 1
0012    GSET     3   2      ; "sink"
```

This confirms literal templates, key-form-specialized operations, and the bulk multires store are compiler-visible mechanisms, not merely C API optimizations. No runtime timing, collision-distribution, or Python speedup measurement was performed.

## 3. Python semantic gaps

### 3.1 Order and keys change the correct dictionary design

Python dicts preserve insertion order; overwriting preserves position, deleting and reinserting moves a key to the end. Equal numeric keys such as `1`, `1.0`, and `True` denote the same mapping entry ([P1]). Values may be `None`; it cannot mean “deleted” as Lua nil does. Arbitrary hashable keys introduce Python calls, errors, and reentrancy during hash and equality.

CPython's compact dict separates `dk_indices` from append-ordered `dk_entries`; iteration scans entries, while indices hold compact entry numbers or EMPTY/DUMMY. General entries cache a hash; Unicode-only entries omit the per-entry hash because the string already caches it ([C1], [C2]). This is the right baseline for our **ordered** dictionary, even though it adds an index-to-entry dependent load versus LuaJIT's direct node.

That dependency is real: a cold first probe may need slots → entry → value, versus LuaJIT node → value. The compensating wins are compact indices, densely packed iteration, no `next` pointer per entry, and direct indexed loads on cached sites. These are design hypotheses, not measured universal superiority.

Generic key equality can resize/clear the dictionary or recursively perform another lookup. CPython roots the candidate key and restarts when the key table or candidate changed ([C7]). Our interpreter must likewise not retain a raw entry reference across a Python call, GC safepoint, or resize. Returning `&mut Value` from the general insertion API would encourage exactly that bug.

Do not intern all dictionary strings just to mimic Lua: Python strings can be huge and short-lived; identity of arbitrary key objects may be observable. Canonicalize compiler names, use pointer equality as an early success test, and use cached content hash plus code-point equality otherwise. Do not replace a stored first key with an equal later key.

### 3.2 Lists, tuples, and sets are separate semantic objects

A list is a contiguous logical sequence with explicit length/capacity, supports negative indexing, and may contain `None` at every position. A tuple is fixed-length and immutable after construction; a set is unordered and does not need an insertion-order entry log ([P1]). LuaJIT's nil holes, dense/sparse migration, and boundary-search `lj_tab_len` do not transfer (`lj_tab.c:304-369,622-670`).

Fast indexing must guard exact list/tuple type before bypassing subclass `__getitem__`; generic indices may invoke `__index__`, including arbitrary Python code ([P2]). A negative small integer can be normalized without calling Python. Huge integers must be range-checked, not truncated to 32 bits. For an exact list, a missing index raises `IndexError`, not a nil result.

Sets can borrow precomputed hashes and inline first probes without preserving order. Equal-key/rehash/reentrancy rules still apply. Frozenset may cache its aggregate hash after construction; tuple hash caching is optional and must never assume its elements' hashing cannot raise.

### 3.3 Attribute lookup is not `__index`

For ordinary `object.__getattribute__`, resolve the class attribute through the MRO, honor a descriptor with `__get__` plus data-descriptor status first, then inspect instance storage, then non-data descriptor/class value, then raise `AttributeError`. The outer attribute protocol may invoke `__getattr__`; overridden `__getattribute__` must be respected ([P3], [C5]). A descriptor defining only `__set__`/`__delete__` does not magically supply a getter.

Consequences for a fast `obj.x`:

- An existing instance `x` is insufficient evidence to skip the type lookup: a class property can override it.
- Adding a descriptor to a base class must invalidate derived-type plans.
- Mutating the **descriptor's type** can change whether an existing class value is a data descriptor, without mutating the receiver type.
- Metaclass lookup for `C.x`, `super()` lookup, `__slots__`, and overridden hooks need distinct plans/generic algorithms, not instance-dict fallbacks.
- A method call can use function-plus-self without allocating a bound-method object, but evaluating `obj.method` as a value must return the correct bound object; defer call protocol details to the calls slice.

CPython's `tp_version_tag` and method cache provide a direct precedent: `PyType_Modified` invalidates subclasses, and `_PyType_Lookup` caches by version and name, including successful absence ([C8]). The type tag is not a dictionary mutation counter and cannot be copied into instance storage as a universal validity proof.

### 3.4 Shared keys are useful; hidden classes are not mandatory

CPython 3.11 introduced managed dict/value pointers to allow lazy `__dict__`; 3.12 combines the dictionary/value distinction in a tagged pointer. CPython 3.13 embeds the values in the object, explicitly saving a load ([C3], [C4]). Thus “3.11+ inline values” needs a version qualification: managed shared-key values first, physically inline values later.

For us, choose a shared-key schema plus inline values as the initial ordinary-instance representation. A full property-transition hidden-class system may improve stable construction patterns [INFERENCE], but is not necessary to get stable slot numbers. Per-instance insertion order still needs recording: two objects sharing keys can assign those keys in opposite orders. `__dict__` must become an actual coherent mutable mapping when exposed, not a snapshot.

### 3.5 Missing attributes/globals are frequent, but not pure

A missing raw dictionary key can be returned as an internal status without constructing `KeyError`. Likewise a lookup plan can cache “no class entry” without constructing `AttributeError`. Public `d[k]`, `hasattr`, `getattr(default)`, descriptor exceptions, and `__getattr__` must still implement their actual exception semantics; not every `AttributeError` means the same internal miss ([P3], [P4]).

Python globals search module globals and then builtins; cached builtin hits depend on the **absence** of a module global of the same name. CPython's specialized handlers guard keys versions and reload the live value from an entry, rather than caching the value indefinitely ([C6]). Module `__getattr__` for attribute access and lexical `LOAD_GLOBAL` are different operations ([P2]).

## 4. Proposed design for our Rust interpreter

**All Rust and assembly below are uncompiled design sketches.** No recommendation depends on nightly features. `#[repr(C)]`, raw pointers, explicit unions/tags, and ordinary out-of-line helpers suffice; dispatch integration belongs to slice 05.

Let `W = size_of::<Value>()`, evaluated at either **8 or 16 bytes**. `Value` must supply internal `Missing` and exact type/tag tests; `Missing` is never a user-visible value or a GC pointer. The following illustrative common header is a contract placeholder, not a replacement for slice 04's collector design:

```rust
#[repr(C)]
struct GcHeader { gc_word: usize, ty: *mut Type }
#[repr(C)]
struct Dict {
    gc: GcHeader,
    storage: *mut DictStorage,
    len: usize,
    layout_epoch: u64,
    mutation_epoch: u64,
}
#[repr(C)]
struct DictStorage {
    body: DictBody,
    kind: u8,                   // General, Strings, SplitAttributes.
    index_log2_bytes: u8,        // 0,1,2,3 => 1,2,4,8-byte unsigned indices.
    _pad: [u8; 6],
}
#[repr(C)]
union DictBody { combined: CombinedStorage, split: SplitStorage }
#[repr(C)]
#[derive(Clone, Copy)]
struct CombinedStorage {
    indices: *mut u8,
    entries: *mut u8,            // GeneralEntry[] or StringEntry[].
    mask: usize,
    entry_len: usize,           // Includes dead ordered-entry positions.
    entry_cap: usize,
    filled: usize,              // Active + DUMMY index slots.
}
#[repr(C)]
#[derive(Clone, Copy)]
struct SplitStorage { attrs: *mut AttrStorage }
#[repr(C)]
struct GeneralEntry { hash: u64, key: Value, value: Value }
#[repr(C)]
struct StringEntry { key: Value, value: Value }
```

`Value` is assumed eight-byte aligned under both candidates. General entries are **24/40 bytes**, string entries **16/32**, and each index costs 1/2/4/8 bytes per bucket. For comparison, a LuaJIT-shaped `value,key,next` node would cost **24/40** bytes under those same widths. Compactness depends on occupancy and index capacity, not merely the entry width. String-only storage promotes once to General on a non-exact-string key, preserving key identity and entry order.

Keep physical indices/entries in one aligned auxiliary allocation when convenient; the two pointers let the hot code avoid recomputing variable-width offsets. Allocation owners, not Rust `Vec<Value>` destructors, expose those regions to the tracing collector. Use `Layout` checked arithmetic for sizes, padding, and flexible tails.

### 4.1 Ordered dictionary algorithm and epochs

Use a conservative, boring open-addressing baseline: power-of-two slot count, maximum two-thirds active/filled occupancy, compact unsigned indices with the top two representable values reserved for EMPTY/DUMMY, and the perturbation recurrence from [C1]. Benchmark this against alternative probing before changing the baseline.

1. Compute the Python hash once for the queried key. Exact str uses its cached keyed content hash; exact small int uses the numeric-hash contract; all others can call Python and return an exception.
2. First probe is `hash & mask`. EMPTY means absent; DUMMY continues. An active entry first tests identity, then stored hash where present, then exact-string equality or generic Python equality. String-subclass cases use the generic protocol.
3. On a generic equality call: root dictionary, query, and candidate key; save `mutation_epoch`; retain no entry pointer/reference; after return reacquire storage and restart if the epoch changed. Propagate equality/truth-conversion exceptions. This is intentionally more conservative than checking just key-table identity.
4. Existing-key overwrite updates only its value and barrier, leaves its entry position and original key unchanged, and increments `mutation_epoch` only if the value actually changes under the chosen internal identity test.
5. New insertion appends an ordered entry and updates one index. Deletion makes the index DUMMY and the entry dead, clears key/value to `Missing`, and decrements live count. Reinsert appends; it does not resurrect the old entry's order position.
6. Rebuild when filled occupancy or dead ordered entries reaches the policy limit; append surviving entries in old order, recompute only bucket placement using cached hashes, and increment `layout_epoch` before any stale index can be used again.
7. Increment `layout_epoch` for every key insertion/deletion, compaction, key-kind change, and storage replacement; increment `mutation_epoch` for every actual value/key/layout mutation. A key-layout epoch is thus sufficient for cached live entry positions, while a mutation epoch is needed across user code or for cached values.

Use monotonically assigned 64-bit epochs; on exhaustion disable/cache-clear and reset under a stop-the-world boundary rather than allowing ABA. Guard dictionary identity separately when dictionaries can change. A `popitem()` implementation walks backward through dead tail entries and may shrink the tail; it must preserve all remaining live indices and the iterator invalidation contract.

For dictionary iterators capture key-layout epoch and ordered cursor. Detect key-set/layout mutation, not ordinary replacement of an existing value; do not let value overwrites spuriously become key-mutation errors. Exposing insertion order is part of the semantics, not a debug-only property.

The generic API returns `Lookup::{Found(Value), Missing}` or a VM exception; setters return success/error and **never** an externally held mutable slot. A no-safepoint exact-string helper may return a short-lived internal entry index. Use an error status rather than constructing exceptions for private misses.

### 4.2 Specialized dictionary handler

For `DICT_GET_NAME`, the bytecode holds the canonical name and cached hash. Guard exact Dict + string-key storage, inline the first compact-index load and pointer-identity comparison, and load the value on success. On collision, nonidentical equal string, DUMMY, or General storage, call the shared probe helper. There is no giant copy of the full general algorithm in every opcode.

A two-level cache can supersede even the first probe: `(dict identity, layout_epoch, entry_index)`. Reload the live value at that index after guards; do not cache a raw `Value *`. `DICT_SET_NAME` uses the same guarded index for an overwrite, increments mutation epoch, and invokes the barrier. Missing-key insertion stays in the helper because it may resize or promote storage.

A cached-value global optimization would need mutation epochs; initially **do not cache values**, only entry locations. This avoids invalidating globals caches every time a counter is updated.

### 4.3 Lists, tuples, and sets

```rust
#[repr(C)]
struct List {
    gc: GcHeader,
    len: usize,
    cap: usize,
    items: *mut Value,
}
#[repr(C)]
struct Tuple {
    gc: GcHeader,
    len: usize,
    // Value[len] follows at align_up(sizeof(Tuple), align_of(Value)).
}
#[repr(C)]
struct Set {
    gc: GcHeader,
    buckets: *mut SetEntry,
    controls: *mut u8,           // EMPTY / LIVE / DUMMY; not user values.
    mask: usize,
    used: usize,
    filled: usize,
    mutation_epoch: u64,
}
#[repr(C)]
struct SetEntry { hash: u64, key: Value }
```

List length is explicit and O(1). Start with separate resizable storage; do not add small-list colocation until allocation profiles justify the growth/copy tradeoff. Use a 1.5x geometric capacity policy with checked arithmetic, and reserve exactly when a literal/known-size operation supplies a trustworthy count. A subsequent benchmark may justify a different factor; this is not copied from CPython.

Exact-list small-int load: load length; if index < 0, add length with a full-width checked/range-aware operation; unsigned compare against length; load `items[index]`. Never narrow an arbitrary Python integer. Generic `__index__` can mutate the list: normalize the returned index and reacquire current length/items after that call. Store uses the same current bounds and one container barrier. Slice/copy/extend algorithms may bulk-copy only after overlap/alias and potential reentrancy are resolved.

Tuple allocation includes inline elements, publishes only fully initialized contents, and traces exactly `len` elements. For a tuple under construction, maintain an initialized prefix rooted by the constructor frame. Tuple items cost **8N/16N** bytes; list capacity costs **8C/16C**. In a hypothetical 64-byte line this is eight/four slots; actual cache lines and object alignment are target-dependent.

Set entries cost **16/24** bytes plus one control byte per bucket; sets need no ordered entry vector. Use the same hash/equality/restart rules as dicts. Frozen sets reuse the representation with an immutable flag and separately cached aggregate hash. No SIMD requirement or CPU-specific control-byte encoding in the initial implementation.

### 4.4 Instance attributes: shared schema, inline values, coherent dict

```rust
#[repr(C)]
struct AttrLayout {
    gc: GcHeader,
    parent: *mut AttrLayout,     // Optional immutable-prefix predecessor.
    names: *const *mut Str,      // Canonical exact strings, stable slot indices.
    name_index: *mut NameIndex,  // Private exact-string lookup table.
    count: u32,
    _pad: u32,
}
#[repr(C)]
struct Instance {
    gc: GcHeader,
    attrs: *mut AttrStorage,
    materialized_dict: *mut Dict,// Null until __dict__ requested/replaced.
    // Embedded AttrStorage + fixed class-selected number of Value slots
    // follows for ordinary instances. attrs may later point out-of-line.
}
#[repr(C)]
struct AttrStorage {
    owner: *mut Instance,        // Traced owner keeps embedded storage alive.
    layout: *mut AttrLayout,
    mutation_epoch: u64,
    live: u32,                  // Max 32 shared slots in this initial design.
    capacity: u8,
    order_len: u8,
    mode: u8,                   // Shared; DictOnly after spill/replacement.
    _pad: u8,
    order: [u8; 32],            // Per-instance slot insertion order.
    // Aligned Value[capacity] immediately follows.
}
```

This sketches an explicit, maintainable representation rather than a hidden tagged-pointer ABI. Its 64-byte attribute metadata is deliberately visible overhead: at 16-byte values eight slots add 128 bytes, versus 64 at eight-byte values. Measure whether reducing the shared cap/order bytes is worthwhile; do not claim this is automatically smaller than a tiny combined dict. A moving collector must recognize embedded storage as an interior region and repair/rederive it; a non-moving collector avoids that requirement.

Each type maintains its latest immutable layout. Extending a layout preserves all old slot numbers; another instance can keep an older layout. New attribute additions transition an instance to a compatible layout and grow/spill values if needed. Cap schemas at 32 keys and spill to an ordinary combined dict beyond that, on unsuitable key insertion, or on explicit `__dict__` replacement. Stable **indices**, not stable value addresses, are the optimization.

All names in layouts are canonical strings; a dynamic equal exact-string key resolves to the canonical slot without replacing the key object semantics of a previously exposed dictionary. For shared storage keys are the canonical stored names from creation; insertion of an equal runtime key preserves that original name. A string subclass/non-string `__dict__` key triggers combined storage rather than assuming exact-string semantics.

A real `__dict__` is lazily allocated as `DictStorage::SplitAttributes` referencing the same `AttrStorage`. It must keep the owner alive while that storage is embedded. Its mutation methods update live bits, order bytes, and epochs in the common storage; deleting and reinserting a key changes **that object's** order. Dict iteration reads the per-instance order, not layout-name order.

On conversion to combined storage, update the existing materialized Dict object **in place**, preserving aliases held by Python code, then set the instance's fast-storage mode to DictOnly. Replacing `obj.__dict__` attaches the new actual dict; the old dict remains a separately valid object. Mode changes force all direct-slot plans to miss. Guard the AttrStorage epoch for split-dict operations and synchronize the exposed Dict's epochs on every shared mutation; no detached snapshots or duplicate independent values.

The initial shared empty layout can have four inline slots for ordinary instances; class allocation policy may choose another fixed inline capacity for later instances without changing slot numbering. Capacity is per storage, and every direct access requires a layout/capacity proof. `__slots__` descriptors instead use fixed offsets in the class's instance layout and their own plan; multiple-inheritance layout compatibility is the type subsystem's responsibility.

### 4.5 Type flags, resolution cache, and invalidation

```rust
#[repr(C)]
struct TypeLookupState {
    effective_epoch: u64,        // Invalidate for this type + subclasses.
    flags_epoch: u64,            // Validity of cached protocol/absence flags.
    flags: u64,                 // Generic get/setattr, no-getattr, etc.
    mro: *mut Tuple,
    namespace: *mut Dict,
    latest_attrs: *mut AttrLayout,
    method_cache: *mut MethodCacheEntry,
}
#[repr(C)]
struct MethodCacheEntry {
    receiver_type: *mut Type,
    name: *mut Str,
    effective_epoch: u64,
    protocol_epoch: u64,
    class_value: Value,          // Missing means a genuine MRO miss.
    descriptor_type: *mut Type,  // Null for missing/non-descriptor plan.
    descriptor_type_epoch: u64,
    plan: u32,                  // Instance, DataDescr, NonData, Class, Missing.
    slot: u32,
}
#[repr(C)]
struct AttrIc {
    receiver_type: *mut Type,
    type_epoch: u64,
    protocol_epoch: u64,
    layout: *mut AttrLayout,
    byte_offset: u32,
    plan: u16,
    _pad: u16,
    class_value: Value,
}
```

These fields belong logically to Type; whether embedded or pointed-to is left to the type-object owner. Start with a bounded direct-mapped per-interpreter method cache and one monomorphic AttrIc per eligible bytecode site. Larger polymorphic caches require evidence. GC traces/clears cached objects; a stale epoch is **not** enough to make a dangling pointer safe.

Use `effective_epoch` invalidation for namespace/base/MRO mutations, propagating to descendants as in [C8]. Maintain resolved protocol flags analogous to `nomm`: absence of `__getattr__`, default `__getattribute__`/`__setattr__`, descriptor protocol bits, and special-method availability. Never read a flag unless its validity epoch matches.

For initial correctness, also maintain a **global protocol_epoch** bumped on mutations of `__get__`, `__set__`, `__delete__`, relevant attribute hooks, or `__bases__` changes. Guard it on descriptor-classification-dependent plans. This catches a descriptor-type mutation whose instances are class values on unrelated receiver types, without a reverse dependency graph. If all type mutation is rare, conservatively bumping this epoch on every type mutation is acceptable initially. Per-descriptor-type dependencies can later reduce broad invalidations; the explicit descriptor fields leave that option open.

A cache lookup distinguishes a genuine negative MRO result from an exception during lookup. Do not cache an error as absence. Type namespace changes must all go through mutation hooks, including changes exposed through class/metaclass APIs. Type's public `__dict__` is a controlled view, not an untracked mutable back door ([P2]).

### 4.6 Attribute-load instruction-level sketch

This is the **instance-slot hit plan only**, not the complete attribute protocol. At fill time establish default `__getattribute__`, compatible object layout, no overriding data descriptor for this name, and a canonical name-to-slot mapping. `protocol_epoch` guards the classification assumptions; `type_epoch` guards owner/MRO semantics. Layout identity plus a non-Missing slot proves capacity and current instance presence.

Uncompiled AArch64 sketch, eight-byte Value, x19 = interpreter state, x20 = decoded instance, x21 = IC, x22 = destination slot:

```asm
ldr  x9,  [x20, #OBJECT_TYPE]
ldr  x10, [x21, #IC_TYPE]
cmp  x9, x10
b.ne attr_slow
ldr  x11, [x9,  #TYPE_EFFECTIVE_EPOCH]
ldr  x12, [x21, #IC_TYPE_EPOCH]
cmp  x11, x12
b.ne attr_slow
ldr  x11, [x19, #VM_PROTOCOL_EPOCH]
ldr  x12, [x21, #IC_PROTOCOL_EPOCH]
cmp  x11, x12
b.ne attr_slow
ldr  x13, [x20, #INSTANCE_ATTRS]
ldrb w14, [x13, #ATTR_MODE]
cbnz w14, attr_slow              // Shared == 0; replacement/spill is cold.
ldr  x14, [x13, #ATTR_LAYOUT]
ldr  x15, [x21, #IC_LAYOUT]
cmp  x14, x15
b.ne attr_slow
ldr  w16, [x21, #IC_BYTE_OFFSET]  // Offset includes AttrStorage header.
ldr  x0,  [x13, x16]
cmp  x0, MISSING_ENCODING        // Pseudo operand: materialize if needed.
b.eq attr_slow
str  x0,  [x22]
b    dispatch_next
```

Decode/type-tag validation of the receiver happens before this sketch. No Python call, allocation, safepoint, or mutable reference spans the guard-to-load interval. Cache metadata is constant for this instruction execution. Generic/fill code reacquires all addresses after calls, handles descriptors/`__getattr__`, and can update the plan only outside this interval.

For a **16-byte Value**, byte offsets use stride 16; form `x17 = x13 + x16`, `ldp x0,x1,[x17]`, test the tag word `x1` for Missing, then `stp x0,x1,[x22]`. For an eight-byte Value the single-word tag/encoding test applies. The 16-byte case doubles element traffic and register payload; pair loads/stores can keep instruction count close, but do not halve bandwidth or scanning cost. On x86-64 use two scalar loads/stores or a measured SIMD pair; do not assume one scalar move copies the Value.

A specialized `STORE_ATTR` uses a separately proved store plan: default `__setattr__`, no overriding set/delete descriptor, compatible layout, current Shared mode. For a present slot it stores, bumps the mutation epoch(s), and executes the GC barrier. For an absent slot it also sets the live bit and appends the insertion-order byte; initially keep this case in the cold helper to avoid code bloat. A property setter is a call plan, never an instance-slot overwrite.

For class values and method calls, cache resolution/descriptor classification but still obey binding and instance-shadowing. Do not cache arbitrary property return values. A missing-plan hit must still test instance storage and call `__getattr__` if present; “no MRO entry” alone is not “attribute missing.”

### 4.7 Global/builtin cache and literal construction

`GlobalIc = {globals_identity, globals_layout_epoch, builtins_identity, builtins_layout_epoch, entry_index, source}`. For a module-global hit, guard globals identity/layout, then load current value. For a builtin hit, additionally guard the globals-absence proof and builtins identity/layout. Names come from the interned constant pool. Generic mapping namespaces use their real lookup protocol and are not silently treated as exact dicts. Changes of builtins binding are detected through the frame/function namespace contract, not assumed impossible.

A dict literal builder knows a size hint but must evaluate each key then value left-to-right and insert at the specified point. Use a prehashed exact-immutable-key template only when this cannot change observable hash/equality calls or evaluation order. Duplicate keys retain the first insertion position and last value; equal-but-not-identical keys retain the first key object. Mutable values and fresh list/dict/set displays are never shared across evaluations.

Borrow TDUP's allocation-size/template idea, not its raw node memcpy: our ordered entry representation differs and the collector may require initialization barriers. For known immutable constant string keys, copy key descriptors/cached hashes, fill dynamic values in source order, and initialize one new container in a no-publication region. If any operation can execute Python, publish/root the initialized prefix before it.

### 4.8 Unsafe invariants

- Active dictionary indices are in range and name a live entry; DUMMY/EMPTY never index entries. Width promotion preserves sentinel separation.
- Every live `Value` is initialized and correctly tagged. Spare list capacity, dead entries, and uninitialized constructor tails are never scanned as roots.
- No Rust reference into resizable backing storage survives a call, allocation, safepoint, or structural mutation; raw pointers are reacquired afterward.
- Dictionary/list/attribute writes obey the collector barrier, including **new keys** as well as values. Barrier elision requires an explicit fresh/unpublished-object proof.
- Embedded attribute storage is traced through its owner; external dict aliases retain that owner or a detached allocated storage object. Moving GC needs interior-pointer repair/rederivation.
- Type/layout/cache identity is not reused while cached references can survive. Epoch overflow cannot silently revalidate old cache entries.
- Cache epochs are semantic invalidation, not memory synchronization. Start with a single interpreter mutator or a VM lock; a concurrent collector/multi-mutator design must supply its own atomic publication/barrier rules.

## 5. Cross-subsystem contracts

**01 — values/numbers:** supply W=8/16, Missing tag, exact-type tests, identity comparison, Python-compatible equal-numeric hashes, and rooted hash/equality calls. Full i64 small integers must not be truncated for indexing. Dict string entries cost 2W, general entries 8+2W; direct indexed operations have stride W. Identity success for the same NaN key is intentional; numeric equality alone is insufficient for dictionary matching ([C7]).

**02 — strings:** intern bytecode attribute/global names and special protocol names, keep canonical handles live through code/type/layout roots, and cache a process-keyed content hash for exact str. General dicts must accept equal noninterned strings. Intern IDs may accelerate private name maps, but **cannot** replace the public equal-string hash domain. Unicode name identity/canonicalization is not ASCII-only.

**04 — GC/allocation:** define common header, object movement policy, aligned variable-tail allocations, initialization rooting, and one container write barrier. Caches are traced or cleared roots, never untraced stale pointers. Inline values increase scan/traffic by 2x at W=16; use initialized-prefix/live-bit scanning. LuaJIT-style re-greying is conditional on collector invariants, not imposed as a universal rule.

**05 — dispatch:** provide no-safepoint exact-container hot regions, cold helper exits with saved PC/frame roots, and cache metadata access without a hash lookup. Inline the first probe/direct cached slot, not generic user equality. Count code-cache cost when duplicating handlers across key forms. Arm64 pair loads are optional lowering, not a Value ABI requirement.

**06 — calls/control:** helpers can return Value/Missing/Exception without constructing exceptions for private misses; actual Python operations still expose correct errors. Descriptor, equality, hashing, `__index__`, and overridden attribute hooks can enter Python/reenter containers. Method-call plans may pass callable+self directly, but attribute-value evaluation must materialize binding when required.

**07 — frontend:** canonical name constants, exact literal count hints, preservation of evaluation order, and shared template keys only when no Python-visible call/identity changes occur. No general constant-folding of mutable mappings or user-defined hashes. Ordinary class bodies can use custom namespace mappings ([P2]).

**08 — bytecode:** distinguish generic subscript, constant-name dict access, LOAD_ATTR/STORE_ATTR, and LOAD_GLOBAL logically; specialization may share physical opcodes. Give each eligible site a bounded side-cache index. Cache offsets are bytes derived from W, never Lua's hardcoded eight-byte slot scale. Exact-container guards must remain explicit even with compiler-known source syntax.

**Type owner/integrator:** centralize class namespace/MRO mutation, descendant invalidation, special protocol epochs, `__class__` compatibility, metaclass/class attribute algorithms, and shared schema ownership. Reuse one attribute/descriptor resolver for cache fill and generic semantics; no second subtly different MRO implementation in assembly.

## 6. Risks & validation plan

Only the bytecode-listing command in §2.9 was run. The following are proposed validation work for the eventual interpreter, not completed measurements or promises of a specific speedup.

### Semantic tests before speed tests

1. Ordered dict: overwrite, delete/reinsert, duplicate literal keys, `popitem`, clear/rebuild, iterator with value overwrite, key mutation during iteration, compact-index width transitions, equal numeric keys, same/different NaN objects, None keys/values, and large integers.
2. Reentrancy: keys whose `__hash__`, `__eq__`, or comparison-result `__bool__` clears/resizes the dict, collects garbage, raises, or recursively looks up the same key. Verify no retained references into freed storage and no exception-to-Missing conversion.
3. Attribute precedence: property versus existing `__dict__` value; non-data descriptor shadowing; deletion/reinsertion; descriptor type gaining/removing `__set__`; base-class monkey patch; MRO/base replacement; `__class__` reassignment; overridden get/set hooks; `__getattr__`; slot descriptors; metaclass descriptors; `super()`.
4. Shared values: objects assign same names in opposite orders; shared schema extension; spill beyond 32 keys; `vars(obj)` aliases survive promotion; direct dict mutation updates attribute reads; replacing `__dict__` leaves old aliases valid; GC while only an exposed embedded-storage dict keeps the owner alive.
5. Global cache: builtin hit then shadow globally, delete global then reveal builtin, replace existing global/builtin value, replace namespace identities, custom mappings, and NameError paths. Never retain a cached builtin after a newly inserted global shadows it.
6. Sequence semantics: negative/huge indices, bool and custom `__index__`, `__index__` mutating target, subclass overrides, slices, self-extend, tuple construction under GC, and empty sequences.
7. GC stress: force collection at every permitted allocation, alternate black-container overwrites and new-key insertions, bulk initialization, storage spills, cache clearing, and embedded/interior storage movement if the collector moves objects.

### Microbenchmarks linked to each expected payoff

- **Name hashing/identity:** exact interned versus equal freshly constructed strings at lengths 1, 8, 64, 1024; measure hashing, first probe, and hit time separately. Keep key creation outside the timed lookup variant, plus a separate end-to-end variant.
- **Ordered dict storage:** sizes 0, 1, 4, 8, 32, 256, 4096, with integer/string/mixed keys; random hits/misses, all-same-hash adversarial keys, update-heavy loops, delete/reinsert churn, and full iteration. Record bytes/live entry, allocations, probe distribution, cycles, and cache misses.
- **Inline probe versus helper:** build identical generic-helper, first-probe-inline, and cached-index variants; monomorphic and megamorphic receiver sets; inspect handler size and instruction-cache misses as well as ns/op. This isolates dispatch/code-size effects from hash-table layout.
- **Lists/tuples:** sequential/random indexing, negative indexing, append with/without reserve, list displays, tuple displays, exact-list extend, and subclass fallback. Compare W=8/16 for bytes copied, allocations, throughput, and GC scan cost.
- **Shared attributes:** millions of objects with 2/4/8/16/32 attributes; same and reversed assignment orders; some materialize dicts, some replace/spill. Compare per-object dict, shared out-of-line values, and embedded values. Report total retained memory including schema/order/owner overhead.
- **Attribute caches:** repeated `obj.x`, `obj.method()`, property getters, slot reads, missing `getattr(default)`, and `hasattr`; receiver polymorphism 1/2/8/64; MRO depths 1/5/20. Measure hot hit cost and invalidation/refill separately, including descriptor-type mutation.
- **Global/builtin caches:** global counter changing value each iteration, stable builtin reads, shadow/unshadow, globals shared by many functions, and builtins replacement. Compare whole-dict mutation epochs against key-layout epochs to quantify unnecessary invalidation avoided.
- **Negative protocol flags:** repeated raw class-name misses with and without `__getattr__`, failed descriptor lookup, and dunder mutation. Confirm a hit actually removes MRO/dict work, rather than merely shifting it into another helper.
- **Barrier batching:** old black list/dict receiving immediate versus fresh GC-pointer values, dense batch construction, and repeated overwrite of one container. Compare parent-only re-greying with target-color checks under the actual collector; report additional rescanned slots, not just store throughput.
- **Templates/reserve:** construct constant-key dictionaries and lists at multiple sizes; vary dynamic values and duplicate keys. Compare ordinary insertion, reserve-only, and safe key-template initialization; count hashing, allocations, copies, and retained template memory.

Run on both aarch64 and x86-64, pin interpreter/JIT configuration, warm steady-state cache sites, and report cold startup separately. LuaJIT comparisons should explicitly use `-joff` to isolate interpreter behavior, then optionally run JIT-enabled as a separately labelled experiment. Its Lua table semantics are not a Python dict correctness/performance baseline.

No percentage speedup is claimed. The principal architectural risk is overbuilding cache/state machinery before semantic correctness; the principal low-level risk is an apparently valid epoch guarding a dangling pointer or an unguarded descriptor-classification dependency.

### External primary references

- [C1] CPython 3.12 compact dict, probing, insertion order, resizing: https://github.com/python/cpython/blob/v3.12.0/Objects/dictobject.c#L9-L180 — source comments mention a stale 16-key split limit; the actual contemporary limit/order byte representation is in [C2], not that comment.
- [C2] CPython 3.12 dict layouts, general/Unicode entries, keys versions, shared values/order bytes: https://github.com/python/cpython/blob/v3.12.0/Include/internal/pycore_dict.h#L20-L145 and https://github.com/python/cpython/blob/v3.12.0/Include/internal/pycore_dict.h#L177-L189
- [C3] CPython 3.11/3.12 managed dict and values history: https://github.com/python/cpython/blob/v3.12.0/Objects/object_layout.md
- [C4] CPython 3.13 embedded values and materialized dictionary behavior: https://github.com/python/cpython/blob/v3.13.0/Objects/object_layout.md
- [C5] CPython generic attribute read and descriptor precedence: https://github.com/python/cpython/blob/v3.12.0/Objects/object.c#L1388-L1514
- [C6] CPython global/attribute cache guards and live-value reload: https://github.com/python/cpython/blob/v3.12.0/Python/bytecodes.c#L1355-L1391 and https://github.com/python/cpython/blob/v3.12.0/Python/bytecodes.c#L1803-L1880 and https://github.com/python/cpython/blob/v3.12.0/Python/bytecodes.c#L1947-L1971
- [C7] CPython generic key comparison, rooting, and restart: https://github.com/python/cpython/blob/v3.12.0/Objects/dictobject.c#L958-L1083
- [C8] CPython type invalidation/versioning, MRO walk, positive/negative method cache: https://github.com/python/cpython/blob/v3.12.0/Objects/typeobject.c#L745-L807 and https://github.com/python/cpython/blob/v3.12.0/Objects/typeobject.c#L869-L915 and https://github.com/python/cpython/blob/v3.12.0/Objects/typeobject.c#L4600-L4723
- [P1] Python 3.12 built-in mapping/sequence/set semantics: https://docs.python.org/3.12/library/stdtypes.html#mapping-types-dict and https://docs.python.org/3.12/library/stdtypes.html#sequence-types-list-tuple-range and https://docs.python.org/3.12/library/stdtypes.html#set-types-set-frozenset
- [P2] Python data model, special-method lookup, indexing, class/metaclass behavior: https://docs.python.org/3.12/reference/datamodel.html
- [P3] Descriptor precedence and generic attribute algorithm: https://docs.python.org/3.12/howto/descriptor.html#invocation-from-an-instance
- [P4] `getattr` and `hasattr` public semantics: https://docs.python.org/3.12/library/functions.html#getattr and https://docs.python.org/3.12/library/functions.html#hasattr
