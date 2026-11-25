# 0192 — JSON encoders share one output writer; strings remember that they need no escape; decoders cache object layouts by key identity

## Context

`JSON.stringify` of the json_roundtrip documents took 5.1 ms against node's 2.9 ms (best
of 9, in process), and `json.dumps` of the same data 4.6 ms. Profiles of a scaled-up run
(`target/profile/JsonSort/jsonbig/`) put the time in number spelling (`js_decimal`: a
`trim_end_matches(".0")` searcher, `split_once`, `io::Write` and a checked `from_utf8`, 22 %),
in checked `from_utf8` on every hit of the direct-mapped spelling cache (8.7 %), in small
`memcpy` calls and `reserve` checks of the `String` output (12 %), in rescanning every
property name byte by byte to find escapes, and in the per-object `toJSON` probe and
per-key `canonical_index` of the compact JavaScript encoder. The finished `String` was then
scanned again by `string::from_str`.

On the decoding side, `JSON.parse` chose its layout cache window as `(depth + count) % 8`,
so GeoJSON's `Feature` (depth 2, 3 keys) and `geometry` (depth 3, 2 keys) evicted each other
and every document rebuilt both templates through `ShapeIds::intern`. Python's `json.loads`
built every object with `dict::with_capacity` and one `setitem` (hash and probe) per key.

## Decision

- `objects::json::Text` is the output of both encoders (the JavaScript `JSON.stringify` paths
  and Python's `_json` encoder `Output::Utf8`). Each append tests the spare capacity once and
  copies short pieces with overlapping word loads instead of a `memcpy` call. It records
  whether anything outside ASCII was written, so the finished text becomes a `str` through
  `string::from_ascii_unchecked` without a scan; non-ASCII text still goes through
  `string::from_str`.
- `json::write_js_number` writes `Number::toString(10)` straight into the output: zmij's
  digits are copied once and repositioned only for exponents -6 and 16 to 20. Python's
  `float::adjust_repr` writes bytes directly as well, without `fmt`.
- `NumberSpellings` is four-way set associative (32 sets, round-robin replacement, sets
  initialized on first use) and returns the cached spelling as bytes, unchecked. The
  churn bypass of 6c551946 is unchanged.
- `string::json_plain` computes once per string whether it is printable ASCII without `"`
  or `\` and remembers it in two `Str::state` bits (128, 256). The content of a published
  `str` never changes, and compiled code only ever masks the width and prefix bits, so the
  bits need no invalidation. Both encoders copy such a string between quotes as is.
- The compact `JSON.stringify` encoder remembers the key owners of inline literals it has
  vetted (string keys in property order, no `toJSON`). A dict whose owner is vetted skips
  the `toJSON` probe and the index checks: an inline dict's keys are exactly its owner's.
  Vetting renders the owner's keys once (`"a":`, `"b":`, each piece after a length byte;
  keys that need an escape or are longer than 124 bytes get none), and compact output of
  such a dict copies the pieces, each after a `{` or `,`, between its value words
  (`dict::inline_values`) instead of walking entries and quoting keys. A traversal keeps its
  vetted owners and their pieces in a direct-mapped table and a byte arena; after it
  succeeds, up to 8 of them enter a per-runtime list (`js.JSON stringify cache`, 64 sets by
  address hash) that keeps each cached owner alive, so its address names it for later
  calls. The same list records whether `toJSON` reaches ordinary objects and arrays,
  decided again only when the keys version of `Object.prototype` or `Array.prototype` moves
  (every key change and every `[[Prototype]]` override assigns one).
  `JSON.stringify(value)` without replacer or indent writes into a thread-local buffer kept
  between calls (up to 1 MiB) and tracks the path for cycle detection in a fixed array, so
  a short document allocates only its result.
  Ordinary undefined-valued properties are skipped (with their piece) and dense undefined
  array items write `null` without leaving the compact writer. A literal's persistent
  key-order proof is usable even before its owner has been seen in the current traversal.
  Indented output specializes the same traversal at entry (no per-item indentation checks
  in compact output) and grows one newline-plus-indent prefix with
  nesting depth. If a hook, non-ordinary object or key order needs the general writer, the
  speculative bytes are discarded before any observable access.
  Descriptors that change no encoding stay compact: a dict whose metadata describes only
  data properties, with every non-enumerable one symbol-keyed and no `[[Prototype]]`
  override (memo tags set by `Object.defineProperty`, frozen or sealed records), skips its
  symbol entries; an array whose own-property dict has neither an own `toJSON` nor a
  prototype override (named or symbol expandos, element attributes) writes its elements.
- `JSON.parse` and Python's scanner keep object layouts in pairs of windows chosen by a hash
  of the key identities (the key cache hands out one string per spelling; the heap never
  moves objects), newest first. Python's scanner now builds objects of up to 8 members whose
  keys the key cache holds from a cached literal template (`dict::from_literal_template`),
  as compiled dict displays are built; repeated keys, wider objects and keys outside the key
  cache keep the `setitem` path with its first-position, last-value rule.
  The JS scanner also remembers, per nesting depth (up to 8), the window of the last object
  built there. It compares each key's source bytes against that window's key at the same
  position (only keys that need no escape, so equal bytes are the whole literal) and, when
  the whole layout still holds at the end, builds the object from the window's template
  without the key cache or the window hash. Integer tokens of at most 14 digits below 2^46
  become immediate ints without the float conversion.
  A short Latin-1 key missing from the JS scanner's spelling cache reuses a live interned
  property name when one exists; arbitrary JSON spellings do not enter the intern table.
- JS JSON scanners borrow Latin-1 input. For UCS-2/UCS-4 they project just the requested
  window to one byte per code point, saturating at `0xff`. This preserves all grammar bytes
  and offsets. Literals containing that byte recover their original code points; the rest
  reuse the Latin-1 string and key paths.
- For a large JS input the parser also has a bounded, parse-local cache of short
  unescaped string values. Eight key/value pairs fit the scanner's sixteen inline root slots;
  moderately wide objects (9–64 fields) use a template after a
  repeated fingerprint and a complete ordered-key check. A duplicate or oversized object
  keeps ordinary insertion semantics. New rows have independent value storage, and none
  of the parse-local strings or layout witnesses are retained by the scanner afterward.
- md5 stays the in-tree implementation: measured at 845 MB/s against CommonCrypto's 820 and
  node's (OpenSSL) 875, and json-serde's md5 phase takes 3.77 ms in both x2 and node.

## Evidence

In-process phase timings before the change (`/work/x2/target/release/x2`, best of 9):
json_roundtrip stringify 5.11 ms (node 2.86), parse 6.26 ms (node 10.40); json-serde
stringify 4.20 ms (node 3.42), md5 3.77 ms (node 3.77); Python json_roundtrip `json.dumps`
4.56 ms, `json.loads` 10.13 ms (CPython 33.6 and 33.7). With 28 distinct coordinates, the
old direct-mapped cache put up to 3 values in one slot; the four-way cache holds at most 3
per set for this data and the cache test of `objects::json` checks that every repeated value
hits.

Instructions per operation (`corpus/tools/ops.py`, x86-64, JIT tier) after the cross-call
owner cache, rendered keys and parse hints: `JSON.stringify({ a: 1, b: "x", c: [1, 2] })`
3060 → 1263 (bun 1139), `JSON.parse` of its text 2740 → 1897 (bun 1854). Per record,
stringifying 1000 records with undefined fields 1917 → 1217 (bun 4424); parsing 1000
eight-field records 4696 → 2864 (bun 2208). Whole programs (user-mode instructions):
json_roundtrip 233.9M → 223.7M, json-serde 297.0M → 286.8M.
