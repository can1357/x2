# 0195 — Cheaper code-cache lookup and direct loading of fresh units

## Context

ADR 0033's code cache keys an entry by the source's canonical path, size and modification time.
Each load ran `stat` on the source, `fs::canonicalize` on it (one `getattrlist`/`lstat` per path
component on macOS and Linux), a full `fs::read` of every candidate `.pyc` before checking its
header, then on a miss opened and read the source a second time. A miss encoded the fresh unit as a
cache blob and decoded that blob again to load it, even when nothing was written. The JS/TS
compiler (`ts::compile_module`, `ts::dynamic`) also ran the full bytecode verifier on every unit in
release builds, which Python's compiler only does in debug builds.

Profiles of the JS micro programs' compiles (x2 `--jit=off`, 28 programs, warm loop) showed a
compile with a stale `.pyc` at 74 µs, 60% of it in file-system calls (`open` 34%, `canonicalize`
12.5%), and a cache hit at 34 µs, 90% of it in file-system calls. Of the compile proper, the
verifier took 7.8%, encode + decode 7.7%.

## Decision

- **One open of the source.** `compile_cached` opens the source once; its `fstat` keys the entry and
  a miss reads it from the same descriptor, sized by that `fstat`. A source that cannot be opened
  can still match an entry by `stat`, as importlib's `get_code` allows.
- **Canonical directory per thread.** The key's canonical path is the source's directory
  canonicalized once per thread (memoized by its absolute path) joined with the file's own name.
  The file's own symbolic link is not resolved: such a source is keyed by the link, which only
  changes the entry's name. A directory link retargeted while the process runs keeps its first
  resolution, which again only names entries; size and mtime still come from the opened file.
- **Header and key first.** A lookup reads an entry's 16-byte header, marshal marker and the
  trailer key before the blob; a stale entry costs those reads, not its body. Lookup still moves on
  to the next location after a stale entry, which holds what a write could not put in the first.
- **No round trip.** `compile_module` and the JS/TS loaders return the loaded code. A miss that
  writes nothing loads its unit with `code::load_owned`; a written unit is encoded once and loaded
  from that blob, like a hit. `eval`/`Function` code and the `ast` path of `compile()` load their
  owned units directly too.
- **Verification where units persist.** Release builds verify a fresh unit only before the cache
  writes it (once) and at build time for embedded blobs (`build_tslib.rs` now decodes with the
  verifier, as `build.rs` does). Debug builds keep verifying every TS/JS unit in
  `ts::compile_module`, as Python's `driver::compile` does.

### JS/TS files: content objects and a path index

A second checkout or node_modules copy should not have to compile the same source again.
The JS/TS store has immutable, checksummed objects and a single indexed pack:

- Each object, keyed by `SHA-256(recipe || source bytes)`, is a path-independent bytecode blob, its 32-byte
  ID and its blob checksum. The fixed-size recipe is itself SHA-256 over the bytecode
  magic, TS compiler fingerprint, length-prefixed filename extension (dialect, JSX and
  forced CommonJS depend on it), and JSX options for loaders that accept JSX. On a
  content hit the blob checksum, ID and strict decoder must all agree. On a true miss
  the compiler verifies the unit before the store writes it.
- `pack-v1` starts with 65,536 136-byte path records in 2-way sets. The low 15 bits of the
  absolute path hash select a set, read in one positioned read (one-way slots made ~100 of
  omp's 2,600 modules collide and re-hash their source on every launch). A write replaces
  the record of the same file (recipe, device, inode), else an empty or damaged one, else
  the path's fixed victim. A record contains the recipe, device, inode,
  size, mtime and ctime (seconds and nanoseconds), content ID and index checksum. An
  index hit does **not** read or hash imported source. A stat mismatch reads the file
  once, hashes its bytes, and tries the object before compiling. `x2 FILE` can use
  the bytes and fd stamp from its already-required `.pyc` carrier check. Publication
  requires a regular file's stat to match across the read, and the recorded ctime
  second to have passed before the read (no metadata-only shortcut for a source still
  writable within its filesystem's timestamp tick).
- The same file contains a 65,536-slot content index followed by up to 256 MiB of appended
  objects. A path record points straight to the extent; a relocated checkout uses a content
  record instead. Both records are checksummed. Extents carry the full source ID and blob
  checksum independently of the records; validate both and strictly decode the private bytes.
  Positioned reads copy an extent into private memory, so no file-backed mapping can fault
  on truncation or change beneath already validated references.
- Advertised extents are never rewritten (git-pack model): each VM thread keeps the one
  descriptor it opened for the current root and a reader does no per-lookup `stat` of the
  pack. A writer first checks that the pathname still names its pack and otherwise reopens,
  so a reader on a replaced pack self-heals at its next write. A nonblocking writer lock
  serializes choosing the append offset and publishing the content record; readers never
  lock. The newest object owns a colliding content slot (an old extent stays valid for
  path records that name it). A writer replaces a missing or damaged pack (bad header,
  extra hard link) and a full one with an empty pack, through a temporary file and a
  rename, so no reader opens a pack without its header; abandoned objects go with the old
  file. Busy writers and an unusable pathname (for example a directory) fall back to
  atomically replaced `o<digest>` objects. Colliding path slots only evict hints, never
  bytecode. Partial appends and torn records cannot supply a different object.
  Synthetic `-e` input never gets
  a path index. Old path-specific TS `.pyc` entries are ignored; Python is unchanged.

The root is `<per-user code cache>/<format magic>/ts`, or exclusively
`<sys.pycache_prefix>/.x2-ts/<format magic>` when configured. Without either root,
`<source dir>/__pycache__/.x2-ts/<format magic>` permits local reuse.
`-B`/`sys.dont_write_bytecode` forbids new objects and indices, not reads.
`X2_CODE_CACHE=0` bypasses both. Losing an index or an object is harmless; a missing,
stale or damaged entry is an ordinary miss. The hit/miss counters count **modules**, not
lookup stages; writes count newly stored blobs, not new indices for an existing blob.

This sharing does not substitute matching strings in the constant pool. JS codegen emits
a `Filename` constant for the compiler-supplied static/dynamic import referrer (including
the CJS prologue). The store omits unit filenames, and the loader supplies the caller's
actual filename to the root and deferred children at materialization. Thus relative imports,
stack traces, and introspection see this checkout, while a user literal equal to the old
path is still the original literal. Normal marshal and embedded blobs keep their filenames.

A warm object read reserves its stat extent plus one byte, so the usual read collects
the body and trailer and checks the end without an extra EOF syscall on the loose path. The reader still
checks the ID, checksum, and strict blob framing. The root loader reuses the decoded
unit header for its shell and its tables; children still defer table materialization.
Views into the resulting immutable blob reuse the indexer's extent and reference
checks rather than rescanning constant and keyword-name references while building tuples.

A process shares an already validated, immutable image while deferred code shells still
own it. The weak registry is keyed by the selected store's absolute object path (including
its digest). A packed image is registered under that path with a stamp no file has: any
validated extent with this root and digest is the same code. A loose lookup opens the
selected object and matches its file identity and timestamps;
it does not reread or decode unchanged bytes. A warm object needs one `fstat`: the image
is registered under that stamp, which a subsequent write cannot retain once the ctime
tick has passed. A newly written object's stamp is checked again after reading. A different prefix or replaced
object cannot supply an image just because its trailer claims the same source digest.
Dropping the last owner removes that image's registration. Only bytecode bytes and their
index are shared: each load still binds its own code tree, filename, strings and globals.

### JS/TS lookup before the code cache

As in Bun's directory-entry resolver, each searched directory has a process-wide snapshot
of entry names and types, its canonical path and package manifest. An exact regular file
in a searchable directory needs no individual stat or realpath. Symlinks and possible
case, Unicode or unlisted filesystem aliases still go to the OS for type and canonical
spelling. A failed lookup retries once, replacing the snapshots it searches and rechecking
the enclosing tsconfig. This finds modules created after startup without polling timestamps
on hits. Successfully resolved filenames stick by importer directory, request kind and
specifier (Node's `Module._pathCache` precedent): adding a higher-priority extension,
retargeting a symlink or deleting a file does not change a previously successful pick.

## Evidence

Measured on the JS micro programs before this change (warm loop, per compile): stale entry
74 µs (36 µs with `X2_CODE_CACHE=0`), hit 34 µs; samply attributes the difference to `open`,
`getattrlist`/`readlink` (realpath) and `stat`. The verifier and the encode/decode round trip
were 7.8% and 7.7% of compiling a 236 KB file (`/tmp/fe/big.js`, 20 copies of the 28 programs).
