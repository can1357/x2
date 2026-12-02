# Object layouts and protocols

Covers PLAN.md §2.4: object layouts and protocols.

Crates that must obey this contract: `abi`, `objects`, `gc`, `vm`, `builtins`.

Supporting research: `reports/01-value-repr-numbers.md` §3, §4.6–4.7; `reports/02-strings.md` §4; `reports/03-tables-dicts.md` §3–4; `reports/06-calls-control.md` §3–4; `reports/08-bytecode.md` §4; `reports/00-synthesis.md`. PLAN.md wins wherever research disagrees.

Each starts with `GcHeader`. Details and pitfalls are in the reports named.

| Object | Layout | Source |
|---|---|---|
| `Str` | `hash: i64` (-1 = unknown), `len` in code points, `state` (unit width and flags), `utf16_back: u32` (0 for all BMP; otherwise the distance from the end to the only astral; `u32::MAX` if unknown or not representable). Counting a four-byte string publishes this immutable simple-layout fact when available, without a second scan. Ordinary strings keep their canonical units and zero terminator inline. Concatenation may share append storage across immutable prefixes; C exports retain a stable, zero-terminated view of the individual prefix. A four-byte string ends with a 16-byte `UTF-16` index at an 8-byte boundary after its terminator or prefix (its astral count, first astral position and a lookup cursor, `string::utf16`). | 02 §4.1 |
| `Bytes` | `hash`, `len`, inline payload | 02 §4.1 |
| `BigInt` | `aux` 0: inline `i128`; `aux` 1: `num-bigint` with external digits; otherwise a signed limb count with up to sixteen inline `u64` limbs (the slot may hold more limbs than the count). Python `int` and JavaScript BigInt share this storage, not an arithmetic type: the JS primitive carries its own type in the header and always uses the `Obj` value tag. | 01 §4.6 |
| `List` | `len`, `cap`, `items: *mut Value` | 03 §4.3 |
| `Tuple` | `len`, inline `Value`s | 03 §4.3 |
| `Dict` | compact ordered: index table (1/2/4/8-byte indices) + insertion-ordered entries `{hash, key, value}`; string-only variant omits per-entry hash; `keys_version: u32` invalidated on any key insert/delete | 03 §4.1 |
| `Set` | open addressing, `{hash, key}` | 03 §4.3 |
| `Type` | `version: u32` (globally unique, 0 = invalid, re-assigned on any change to the type or its bases), MRO tuple, namespace dict, flags, slot table for dunders | 03 §4.5, synthesis §3.4 |
| `Instance` | Phase 3: pointer to a per-instance `Dict`. Phase 8: shared-key inline values. Keep all access behind `objects::attrs`. | 03 §4.4 |
| `Function` | `kbase`, `entry_pc`, `code`, `globals`, `defaults`, `kwdefaults`, `closure`, `version: u32`, `fast_arity: u16` (0xffff when a call needs the full binder) | 06 §4.2 |
| `Cell` | one `Value` (may be Unbound). Closures never point into frames. | 04 §4.5 |
| `Code` | §2.6 | 08 §4.6 |

A JS `+` of two proven strings uses the ordinary JS concatenation path, so
repeated appends can share immutable prefix storage. Short templates with
three or four proven strings keep the typed inputs in native roots and compute
the final width and length before allocating a result. A sole nonempty part
still returns that part, and UTF-16 pairing is checked between nonempty parts.

`Bun.stringWidth` can read the current data properties of a small, descriptor-free
literal options object without visiting its default `Object.prototype`. Inherited
options, accessors and proxies instead take the ordered JS option lookup, reading
`countAnsiEscapeCodes`, `ambiguousIsNarrow`, then `perCodePoint`.

String builders can widen complete canonical unit runs directly into the final
payload. JavaScript operations still use UTF-16 distances, not storage indices.
A Latin-1 needle cannot match a surrogate half, so it can search a wide payload
by code point and translate only the match back to units. Aligned slices copy
code points directly unless the slice must decode a pair of stored surrogates.
Display width can sum fixed-width runs of printable independent scalars
without constructing grapheme state. Any escape, joiner, or possible multi-unit
cluster outside the fast subset is measured by the full width algorithm.
Node-API UTF-16 and Latin-1 copies write directly into the caller's buffer;
their bounds and return counts are in UTF-16 units, even when a buffer ends
between an astral character's two halves.

Arithmetic on two JS BigInts with inline limb arrays borrows those arrays directly
for the same magnitude arithmetic as Python (with truncating JS division). The
product of nonzero normalized `n`- and `m`-limb operands has `n+m` or `n+m-1`
limbs: an inline product with at least three guaranteed limbs needs only one
allocation and one top-word test, never an intermediate Python value.
A boxed word times an inline magnitude goes directly to scalar multiplication.
Four-limb sums, differences, and scalar products use fixed-width carry loops;
cancellation still normalizes all the way down to zero. A four-by-four product
accumulates four scalar rows; a square computes only the six distinct cross
products and four diagonal squares. A boxed result uses one eight-word slot
and publishes a signed count of seven or eight. A fused four-by-four
product modulo `2^256 - c` (any nonzero `u64` complement `c`) folds its eight
scratch limbs before trimming, even if the high limb is zero. The signed JS
remainder uses only the product's sign. The fusion's observer guards and the
normal allocator's rooting and allocation notifications still apply.

One byte per bucket, immediately before the dict's index table, records the low byte
of the sentinel to write on deletion. These bytes are left untouched until the first
displaced insertion; until then, the mode byte proves deletion can always leave an
empty bucket. Marked buckets retain their dummy flag until rebuild. A raw table clone
copies initialized flags with the indices. Append credits and insertion-order cursors
are independent of the flags.
Materializing compact values or widening string entries for the first general key
does not by itself double the bucket count: an existing bucket count that can
hold the live entries plus the insertion is sufficient. Full tables retain the
ordinary amortized growth policy. A full private table of at least 2**19 buckets (over 8 MiB of entries) whose
entries are all live and none skipped (filled without deletions) grows by resizing its one buffer
(`Rt::resize_heap_buffer`): entries keep their offsets, so a large buffer that grows within
its reserved address space copies nothing and leaves no old buffer behind; otherwise the live
entries move once to a buffer reserving room for later growth, and the old one dies at the
next minor collection. Only the flags and buckets are rebuilt.

A compact literal's first JS symbol property detaches its ordered key/probe table, not
its string values. The table holds **all** keys in Python insertion order and the
authoritative symbol values; the receiver's original inline words remain authoritative
for its dense string prefix. The high bit of the shape word marks this projection;
`MODE_INLINE | MODE_DETACHED` keeps structural edits out of the ordinary append leaf.
The VM registers its immutable Symbol type; only on the slow path and only for an
object key can a type-pointer comparison select this layout. JS, Python and native
extension writes all use the same dict insertion rule.
Generic value loads, copies and GC visit the same canonical words as cached loads.
JS reflection still applies integer/string/symbol ordering and descriptors; Python
still sees the symbol entries as ordinary identity keys; as `object.__hash__` and
`object.__eq__` decide them, the no-callback probes (`dict::fast_key_hash`, `lookup_fast`)
hash a JS symbol by its rotated `id()` and decline only a non-identical candidate object
with the same hash. A non-symbol structural edit,
watcher, lazy value, or descriptor change affecting strings spills the live prefix to
the detached table and invalidates its guards. No word is reserved solely for symbols.

A JS string-key insertion that outgrows a small literal trains that allocation template
to reserve up to eight inline words on subsequent allocations. Transition guards use
the receiver's actual capacity, including on compiled allocations. A data-only first
spread into an empty literal can reuse the source's compact template with private value
words; beyond inline capacity it seeds the destination's hash table in one copy. A source
whose descriptors hide nothing (frozen, sealed) counts as data-only. A source with hidden
keys (a non-enumerable symbol memo tag) or without a shareable layout (a rest result), and
a rest copy itself, likewise fill a destination that cannot stay an inline literal with one
sized table of the copied string entries, skipping the hidden or excluded keys; a visible
symbol keeps the per-key path. Neither
path changes own-key order or the behavior of getters and symbol descriptors. Templates
memoize whether their immutable string keys already have JS enumeration order. A
bounded per-store-site cache retains the last added key/transition for literal suffixes;
key identity, source shape, prefix identities and actual spare capacity are still checked.
`Object.assign` may seed an empty ordinary target only when the source layout and the
current root prototype version also prove no inherited setter or read-only property.
`for … in` can use the same immutable key-order proof on an exact ordinary
dictionary with no metadata and an unchanged, non-enumerable root prototype.
The iterator still checks candidate ownership after mutations. An empty walk
may share an exhausted internal cursor; it never retains the source.
A traced JS own-property store may canonicalize a fresh computed string on insertion,
just like its interpreter counterpart; a Python store must retain the original key.

The raw shape word `0x8000` (a zero string shape with the suffix bit set) is
distinct from a projected literal. It certifies a *materialized exact dict*
whose keys are exact strings or primitive identity symbols, with at most
symbol data descriptors, no prototype override, watchers, or lazy values.
Both complete-shape and string-shape queries return zero. This certificate
does **not** fix offsets, key order, arity, or presence. Changing the keys,
storage, or descriptor state retires it. JS sites may learn it again by
checking the current table; the ordinary hashed path remains valid throughout.
An ASCII upper/lower mapping writes into the final width-one buffer; an immutable string
may cache that default casing leaves it unchanged. JS affix tests and string searches
compare UTF-16 units without transcoding either operand into temporary buffers. A match
may begin or end between the surrogate halves of a four-byte code point.

A repeated certified materialized layout may also receive a nonzero byte from a
bounded per-runtime interner. `dict::plain_layout(dict)` is zero otherwise. This
byte shares storage with the C API watcher mask: the watcher reads it only with
`MODE_WATCHED`, the JS layout reads it only with `shape == PLAIN_TABLE`, and
these guards are mutually exclusive. IDs are never reassigned. Equal IDs prove
equal string spellings in all physical entry positions; holes and identity
symbols occupy anonymous positions. This is **not** a proof about symbol keys
or complete reflected property order. The interner checks names themselves
after fingerprint selection, and retains at most 255 bounded witnesses.
Named traces may share a bounded per-runtime projection of those witnesses onto a
single string. Indexed by layout ID, a byte is either that string's physical ordinal
or 255 (no prediction, including ID zero). Pointers to published projections remain
valid until runtime teardown; an assigned ordinal is never changed. Projections
neither root receivers nor record their values.

**JS private names.** A JS class with instance private names (`#x` fields, methods and
accessors) gets one hidden trailing field per name, appended to its instance layout right
after the class is created and before any instance exists
(`typeops::reserve_private_fields`, `Type::js_private_fields`). Instances of the class and
of its subclasses (whose layouts extend it) keep each element in its field; `UNBOUND` means
the element is absent, which is the brand check. No descriptor names these fields, so JS
reflection, enumeration, proxies, freezing and `__dict__` never see them. A class that
would inherit an inline `__dict__` switches back to a trailing one, as a `__slots__`
subclass does, and a class with hidden fields never takes the inline form. Two classes
that each added hidden fields never trade instances through `__class__` assignment
(`mro::check_compatible`). Every other receiver of a private name (an object a base
constructor returned, an array, a proxy, a native or builtin-subclass instance, a class's
static names) keeps its elements in a record in the private environment's weak table.

**JS properties on native objects.** A native JS receiver's internal payload is
not its own-property namespace. Enrolled native JS types use a traced trailing
dictionary field (reusing an existing instance dictionary if present), without
allocating the dictionary until needed. JS generators reuse a traced slot that
is otherwise unused for their kind. Neither mechanism enables an instance
dictionary on Python builtins. Typed arrays and buffer views keep their
integer-indexed exotic rules ahead of their existing lazy named-property store.
Native functions, RegExp, string wrappers, arguments objects, and captured
Errors retain their virtual own properties.

String and primitive-symbol keys share one ordinary JS descriptor table. The
receiver of an own or inherited accessor is the JS object or explicit Reflect
receiver, **never** that table. Freezing the object locks its descriptors, not
its collection contents or other internal slots. A cached prototype method or
getter must prove the receiver has no shadowing own property; materializing the
dictionary does not change the receiver's type version. A cached index is valid
only under its current storage/layout and key guards. In particular, string
layout IDs alone never prove symbol identity.

A builtin object's lazy data property (`properties::define_lazy`) is an ordinary
own key with its attributes from the start; its table entry holds the function
computing the value, flagged `ACCESSOR | LAZY`. `properties::own` computes it
and stores the value in place on first read, store or reflection; only
attribute-only internal methods (`HasProperty`, own-key filtering, `[[Delete]]`)
use `properties::own_attributes`, which reports it without computing it. Freezing
or sealing computes every pending one first.

Strings: intern identifiers, attribute/global names and `sys.intern` only (weak table). Hash is SipHash-1-3 with a per-process key, computed lazily, cached. Dict lookups with an interned key try pointer equality first.

JavaScript `toFixed`, `toPrecision`, and `toExponential` with specified precision
choose the greater magnitude on an exact decimal tie. The fixed-point word path
rounds the binary significand exactly. The general decimal formatter corrects
nearest-even ties without changing non-ties; an omitted precision uses shortest
round-trip digits instead. No intermediate JS strings or managed digit buffers
are needed.

Numbers: Python floor division and modulo, exact int/float comparison, `hash(1) == hash(1.0) == hash(True)`, shortest-round-trip `repr` (report 01 §3). Do not copy LuaJIT's number formatting or parsing.
