# 0221 — Small typed arrays keep their bytes inline; Node's codecs and hashes in one native call

## Context

The plan (`docs/roadmap/stdlib-in-rust.md`, P5 item 5) measured `Buffer`, `TextEncoder`/
`TextDecoder` and `node:crypto` hashes at 3.7–5.5× bun. Per operation on the HEAD binary
(32-byte inputs, ns, x2 / bun): `Buffer.from(s)` 298 / 80, `buf.toString('base64')` 328 / 34,
`buf.toString('hex')` 731 / 36, `Buffer.from(b64, 'base64')` 654 / 75 (1 KiB: 4,280 / 201),
`TextEncoder.encode` 85 / 28, `TextDecoder.decode` 105 / 32, `encodeInto` 231 / 17,
`createHash('md5').update(s).digest('hex')` 1,669 / 220, `createHmac('sha256', k)…` 2,499 / 362,
`crypto.hash('md5', s)` 1,340 / 161.

Three costs dominated:

- **Every typed array was three allocations.** `new Uint8Array(32)` (51 ns, bun 8) made an
  `ArrayBuffer` object, a `malloc`ed `Rc<BackingCell>` and the view; both GC objects ran
  finalizers, and the buffer's bytes were charged as external memory. Every `Buffer.from`,
  `encode` and `digest()` paid it.
- **Property reads on typed-array subclass instances were never cached.** `buf.length`
  took 180 ns and `buf.method()` 95 ns on a `Buffer` (2.6 ns on an exact `Uint8Array`):
  the JS inline cache declined every buffer-family receiver but an exact one's metadata.
- **Layers of script around each native**: `toString`'s default parameters read
  `this.length`, a `switch` over encoding names, `TextDecoder.decode`'s default options
  object and stream bookkeeping, and `node:crypto` calling Python `_hashlib` objects
  through attribute lookups and copying every digest through `Buffer.from`.

## Decision

1. **Embedded storage.** A fresh typed array of at most 32 bytes (`EMBEDDED_BYTES`) keeps
   its `BackingCell`, bytes included, inside its own GC object (`JsTypedArray::embedded`,
   `Storage::Embedded`): no `Rc`, no allocation of its own, no external charge, no
   `ArrayBuffer`. The view's cell pointer is published once the object exists and never
   moves (the collector does not move objects), with the same `data`/`byte_len` words and
   `Private` state compiled code already reads. Larger arrays, arrays over an existing
   buffer, `ArrayBuffer`s and shared or external storage are unchanged.
2. **`buffer` on demand.** `buffers::materialized_buffer` makes the `ArrayBuffer` of such an
   array on the first `.buffer`, `subarray`, structured clone, serialization or Node-API
   request and stores it, so its identity is stable. That buffer borrows the cell
   (`BUFFER_EMBEDDED`) and traces the array as its `owner` for its whole life, a transfer's
   detach included; views over it borrow the cell too and keep it alive through their
   traced buffer. Holders say whether their pointer owns a count: a view's `counted` byte
   (offset 34 of `ViewCore`, in former padding), a buffer's flag. A Python export of
   embedded bytes counts in a separately allocated `ExportCounter`, since the lease can
   outlive the array during a sweep; the exporter itself keeps the bytes alive.
3. **One inline-cache plan for typed-array members.** `Plan::TypedMember` (from
   `typed_array::member_plan`) serves named reads and method loads on exact and subclass
   instances (`Buffer` among them): a subclass's JS method, a native method of the kind or
   `%TypedArray%.prototype`, or the live `length`/`byteLength`/`byteOffset`. Guards: the
   class version (MRO, namespaces, prototype views, no reparenting), no own entry for the
   name and no replaced `[[Prototype]]` (`lacks_own`, the `VIEW_PROTOTYPE` flag), and, past
   the subclass, the kind prototype's keys and parent. `typed_member_hint` exposes it to
   the compilers.
4. **Whole operations in one native call**, answering `undefined` (or `false`) whenever
   script must take its general path, which keeps Node's semantics there:
   `bufferToString(buf, enc, start, end)` (Node's bound arithmetic, then its encoding
   check, so an empty range never rejects an encoding), `bufferFromString(str, enc)` (an
   exact `Buffer`), `decodeWhole(input, mode)` for a whole UTF-8, UTF-16 or windows-1252
   `TextDecoder.decode`, and `internal:crypto/native` (in `crates/builtins`, over the digest
   engines `_hashlib` uses): hash and HMAC states with `hashUpdate` taking a UTF-8 string or
   a view and `hashDigest` encoding straight to a string or a `Buffer`. Base64 and hex
   decoding of one-byte strings run over the units with a table; latin1 and UCS-2 encoding
   follow UTF-16 units (an astral character is two units, as in Node).
5. **`Buffer`'s per-call methods are natives with a script fallback.** The numeric
   `read*`/`write*` accessors, `indexOf`/`lastIndexOf`/`includes`, `compare`, `equals`,
   `fill`, `copy`, `write`, `swap16/32/64` and `toJSON` are `js_receiver` natives installed
   on `Buffer.prototype` (`buffers/node_buffer.rs`), and `Buffer.compare`,
   `Buffer.concat`, `Buffer.byteLength` are natives too. `node:buffer` installs them all
   with one call, `installBufferNatives(Buffer.prototype, Buffer)` of `internal:buffer`, so
   its module body runs no loop of its own at start-up. Each answers the common case in
   Rust (a `Uint8Array` receiver, integral Number offsets inside the buffer, values in
   range, a known encoding) and hands every other call, unchanged, to the TypeScript
   method it replaced, which the installation recorded and which carries Node's
   conversions, validation order and error codes. A native therefore never raises a Node
   error itself. `member_plan` admits such natives as subclass methods, so
   `buf.readUInt8(i)` is a cached load and one call.
   `buf.toString` and `Buffer.from` are such natives too, over `bufferToString` and
   `bufferFromString`, and `TextEncoder.prototype.encode` is the native `textEncode`.
6. **Random bytes from a per-thread pool.** `internal:crypto/native` serves `randomBytes`,
   `randomFill*`, `randomUUID` and `getRandomValues` from a 4 KiB per-thread
   pool of the kernel's generator (`arc4random_buf` on Apple systems, `getrandom` on
   Linux, `getentropy` elsewhere), refilled with one call, as OpenSSL's generator serves
   Node; requests of 1 KiB or more (`randomInt`'s 6 KiB cache among them) go to the
   kernel directly. Served bytes are erased from
   the pool, and a `pthread_atfork` child handler makes every inherited pool refill, so a
   parent and its child never serve the same bytes. Python's `os.urandom` keeps one system
   call per request, as CPython's. SHA-1 runs on the CPU's SHA instructions (Armv8, x86
   SHA-NI) like SHA-256 already did, and both compress a whole run of blocks per call.
7. **Node's buffer pool, as node 26 cuts it** (`buffers/node_pool.rs`). `Buffer.poolSize`
   is 65536. `Buffer.allocUnsafe`, `Buffer.from` of a string, an array-like, a view or a
   `toJSON()` result, `Buffer.copyBytesFrom` and `Buffer.concat` take results of more than
   none and fewer than `Buffer.poolSize >>> 1` bytes from one shared pool `ArrayBuffer` of
   `Buffer.poolSize + 64` bytes, starting at its first 64-byte aligned address, each next
   offset aligned to 8 (`allocate`, `fromStringFast`, `alignPool`); a string reserves room
   for 4 bytes a UTF-16 unit, or its encoding's `byteLength` once that estimate reaches the
   threshold. A request the rest does not fit makes a new pool of the `Buffer.poolSize`
   read then; the first takes the value set when `node:buffer` loads, as node makes it
   then. `buffer`, `byteOffset` and `buffer.byteLength` are node's, short buffers included:
   the 32-byte embedding stays only for buffers of their own (`Buffer.alloc`, `Buffer.of`,
   a digest), whose `buffer` matches node's when materialized. `Buffer.allocUnsafe(size,
   alignment)` and `Buffer.allocUnsafeSlow(size, alignment)` align as node's
   `allocateAligned` and `createUnsafeAlignedBuffer`. The pool is zeroed when made and
   untransferable, as node marks it (`transfer` and transfer lists refuse it). The natives
   encode straight into the slice, with no intermediate vector, for the encodings whose
   length is known first (UTF-8 of ASCII, `latin1`, `ascii`, UTF-16).
8. **Statics and namespace members are cached loads.** These library calls go through
   receivers the inline caches did not cover: `Buffer.from` is an own property of a JS
   function, and `codec.decodeUtf8` is a member of a module namespace (`import * as codec`).
   Both are now plans of every JS named site (docs/contracts/caches.md, "Own properties of JS
   functions" and "Module namespace members"): `Plan::FunctionOwn` / `Plan::FunctionData` and
   `Plan::NamespaceLocal`, with trace lowerings. They apply to any program, not only the
   library: a static method call of a function (`Foo.create()`) went from 37 ns to 3 ns, and
   `ns.f()` from 60 ns to 5 ns.

## Consequences

- A small array's `buffer` costs one allocation on first use; code that never asks pays
  nothing. Two views compare by stored buffer only when both have one (the trace recorder's
  aliasing check treats a missing buffer as possibly shared).
- Every typed array object grows by the embedded cell (about 90 bytes) whether it uses it
  or not; arrays over 32 bytes keep their separate cell.
- Two copies of each `Buffer` method's semantics, kept equal by the fixture
  `node_buffer_methods.js` (Node's output, run with and without the JIT): the native's
  accepted cases must be a subset on which it computes exactly what the script would.
- Up to 4 KiB of not yet served random bytes sit in each thread's memory, as in any
  user-space generator.
- A pooled `Buffer` keeps its whole pool alive, as in Node; its `buffer` is the pool and its
  `byteOffset` its place in it. Every pooled allocation reads `Buffer.poolSize` (an own data
  property, found without a full lookup), so changing it takes effect at once, as in Node.
  A `Buffer.poolSize` that is no whole Number when a pool must be made gives buffers of
  their own instead (Node throws or misbehaves there).
- `Buffer` is Node's function, callable with or without `new`, over the internal
  `FastBuffer` class (not exported), whose prototype `Buffer.prototype` is and which the VM
  constructs natively (`NODE_BUFFER`, found through `Buffer.prototype` when the embedded
  `node:buffer` loads). Its statics are enumerable properties, as Node's; library code
  makes buffers with `new FastBuffer` or the statics, never through `Buffer` itself.
- `Buffer.prototype`'s replaced methods are enumerable data properties, as Node's are;
  `readUint8` and the other `Uint` spellings are the same function objects as `readUInt8`.
- `node:crypto`'s key derivations (PBKDF2, scrypt, HKDF) keep using `_hashlib`; `Hash`,
  `Hmac` and `hash()` no longer call Python.
- Fixed while porting, as Node does: `Buffer.from(s, 'latin1')` of an astral character
  gives two bytes; `buf.toString('')` raises `ERR_UNKNOWN_ENCODING`; `toString` with an
  unknown encoding and an empty range returns `''`.
